//! Public Zoo chain observations. The Hanzo log window records inclusion only.

use std::collections::BTreeSet;

use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use super::{ChainNetworkState, GovernanceLinks, QChainState, QuasarState};

const HANZO: i64 = 36963;
const ZOO: i64 = 200200;
const WINDOW: usize = 256;
const DEGRADED: &str = "chain state upstream temporarily unavailable";
const INVALID: &str = "invalid Zoo chain observation or credit event";
const MAX_WEI: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";

fn wei(s: &str) -> bool {
    s == "0"
        || (!s.is_empty()
            && !s.starts_with('0')
            && (s.len() < MAX_WEI.len() || (s.len() == MAX_WEI.len() && s <= MAX_WEI))
            && s.bytes().all(|b| b.is_ascii_digit()))
}

fn hex(s: &str, digits: usize) -> bool {
    s.len() == digits + 2
        && s.starts_with("0x")
        && s.as_bytes()[2..].iter().all(u8::is_ascii_hexdigit)
}

// Cloud emits whole UTC seconds from the Unix epoch to year 9999.
fn timestamp(s: &str) -> bool {
    let format = b"0000-00-00T00:00:00Z";
    if s.len() != format.len()
        || !s.bytes().zip(format).all(|(b, &f)| {
            if f == b'0' {
                b.is_ascii_digit()
            } else {
                b == f
            }
        })
    {
        return false;
    }
    let year = s[..4].parse::<u32>().unwrap_or_default();
    let last = match &s[5..7] {
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => "31",
        "04" | "06" | "09" | "11" => "30",
        "02" if year.is_multiple_of(4)
            && (!year.is_multiple_of(100) || year.is_multiple_of(400)) =>
        {
            "29"
        }
        "02" => "28",
        _ => return false,
    };
    year >= 1970
        && &s[8..10] >= "01"
        && &s[8..10] <= last
        && &s[11..13] <= "23"
        && &s[14..16] <= "59"
        && &s[17..19] <= "59"
}

/// A Hanzo Credited log. Both wei amounts are exact decimal uint256 strings.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "Value")]
pub struct PoAIAnchor {
    pub claim: String,
    pub chain_id: i64,
    pub block: u64,
    pub tx: String,
    pub user: String,
    pub provider: String,
    pub user_wei: String,
    pub provider_wei: String,
    /// Block time, if present. Finality requires separate verification.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub settled_at: String,

    // Preserve field access for callers built against the former research
    // schema. No study metadata comes from or goes into this public route.
    #[serde(skip)]
    pub id: String,
    #[serde(skip)]
    pub kind: String,
    #[serde(skip)]
    pub artifact_sha256: String,
    #[serde(skip)]
    pub study: String,
    #[serde(skip)]
    pub anchor_status: String,
    #[serde(skip)]
    pub recorded_at: String,
}

impl TryFrom<Value> for PoAIAnchor {
    type Error = &'static str;

    fn try_from(row: Value) -> Result<Self, Self::Error> {
        let text = |key: &str| row[key].as_str().ok_or(INVALID);
        if row["chain_id"].as_i64() != Some(HANZO)
            || !hex(text("claim")?, 64)
            || !hex(text("tx")?, 64)
            || !hex(text("user")?, 40)
            || !hex(text("provider")?, 40)
            || !wei(text("user_wei")?)
            || !wei(text("provider_wei")?)
        {
            return Err(INVALID);
        }
        let settled_at = match row.get("settled_at") {
            None => String::new(),
            Some(Value::String(t)) if timestamp(t) => t.clone(),
            _ => return Err(INVALID),
        };
        Ok(Self {
            claim: text("claim")?.into(),
            chain_id: HANZO,
            block: row["block"].as_u64().ok_or(INVALID)?,
            tx: text("tx")?.into(),
            user: text("user")?.into(),
            provider: text("provider")?.into(),
            user_wei: text("user_wei")?.into(),
            provider_wei: text("provider_wei")?.into(),
            settled_at,
            ..Self::default()
        })
    }
}

/// Only live and cached observations can establish a current empty window.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CreditWindowStatus {
    Live,
    Cached,
    Stale,
    #[default]
    Unavailable,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(try_from = "Value")]
pub struct ChainOut {
    pub status: String,
    pub cached: bool,
    pub fetched_at: String,
    pub detail: String,
    pub zoo_mainnet: Option<ChainNetworkState>,
    pub hanzo_mainnet: Option<ChainNetworkState>,
    pub qchain: Option<QChainState>,
    pub quasar: Option<QuasarState>,
    pub poai_anchors: Vec<PoAIAnchor>,
    pub poai_anchors_status: CreditWindowStatus,
    pub governance: GovernanceLinks,
}

// Avoid repeating an unexpected upstream value in a public decoding error.
fn take<T: DeserializeOwned>(doc: &mut Value, name: &str) -> Result<Option<T>, &'static str> {
    match doc.get_mut(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.take())
            .map(Some)
            .map_err(|_| INVALID),
    }
}

fn mainnet(doc: &mut Value, name: &str) -> Result<Option<ChainNetworkState>, &'static str> {
    let net = &doc[name];
    if net.get("height").is_none() || net.get("has_quorum").is_none() {
        return Ok(None);
    }
    take(doc, name)
}

fn observed(net: &Option<ChainNetworkState>, brand: &str, id: i64) -> bool {
    net.as_ref().is_some_and(|s| {
        s.chain_id == id
            && (s.network_id == 1 || i64::from(s.network_id) == id)
            && s.key.eq_ignore_ascii_case(&format!("{brand}/mainnet"))
            && (s.brand.is_empty() || s.brand.eq_ignore_ascii_case(brand))
            && (s.network.is_empty() || s.network.eq_ignore_ascii_case("mainnet"))
    })
}

impl TryFrom<Value> for ChainOut {
    type Error = &'static str;

    fn try_from(mut doc: Value) -> Result<Self, Self::Error> {
        use CreditWindowStatus::*;
        if !doc.is_object() || doc.get("cached").is_some_and(|v| !v.is_boolean()) {
            return Err(INVALID);
        }
        let status = take::<String>(&mut doc, "status")?.unwrap_or_default();
        let cached = take::<bool>(&mut doc, "cached")?;
        let fetched_at = take::<String>(&mut doc, "fetched_at")?.unwrap_or_default();
        if !matches!(status.as_str(), "live" | "degraded" | "unavailable" | "")
            || (!fetched_at.is_empty() && !timestamp(&fetched_at))
        {
            return Err(INVALID);
        }
        let zoo_mainnet = mainnet(&mut doc, "zoo_mainnet")?;
        let hanzo_mainnet = mainnet(&mut doc, "hanzo_mainnet")?;
        let mut quasar = take::<QuasarState>(&mut doc, "quasar")?;
        if let Some(q) = &mut quasar {
            q.kv = q.kv.take().filter(|lease| lease.service == "kv");
            q.sql = q.sql.take().filter(|lease| lease.service == "sql");
        }

        let raw = &doc["poai_anchors"];
        if !raw.is_null() && (!raw.is_array() || raw.as_array().is_some_and(|a| a.len() > WINDOW)) {
            return Err(INVALID);
        }
        let poai_anchors_status = if raw.is_array()
            && !fetched_at.is_empty()
            && observed(&zoo_mainnet, "zoo", ZOO)
            && observed(&hanzo_mainnet, "hanzo", HANZO)
        {
            match (status.as_str(), cached) {
                ("live", Some(false)) => Live,
                ("live", Some(true)) => Cached,
                ("degraded", Some(true)) => Stale,
                _ => Unavailable,
            }
        } else {
            Unavailable
        };
        let poai_anchors = take::<Vec<PoAIAnchor>>(&mut doc, "poai_anchors")?.unwrap_or_default();
        let mut seen = BTreeSet::new();
        for event in &poai_anchors {
            let height = hanzo_mainnet.as_ref().ok_or(INVALID)?.height;
            if poai_anchors_status == Unavailable
                || event.block > height
                || height - event.block >= WINDOW as u64
                || !seen.insert(event.claim.to_ascii_lowercase())
            {
                return Err(INVALID);
            }
        }
        Ok(Self {
            status,
            cached: cached.unwrap_or_default(),
            fetched_at,
            detail: if doc["detail"] == DEGRADED {
                DEGRADED.into()
            } else {
                String::new()
            },
            zoo_mainnet,
            hanzo_mainnet,
            qchain: take(&mut doc, "qchain")?,
            quasar,
            poai_anchors,
            poai_anchors_status,
            governance: take(&mut doc, "governance")?.unwrap_or_default(),
        })
    }
}

// Omit unavailable rows. Encoding an absent list as [] could manufacture a
// current empty window when another client reads the CLI's JSON output.
impl Serialize for ChainOut {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(None)?;
        out.serialize_entry("status", &self.status)?;
        out.serialize_entry("cached", &self.cached)?;
        if !self.fetched_at.is_empty() {
            out.serialize_entry("fetched_at", &self.fetched_at)?;
        }
        if self.detail == DEGRADED {
            out.serialize_entry("detail", &self.detail)?;
        }
        if let Some(net) = &self.zoo_mainnet {
            out.serialize_entry("zoo_mainnet", net)?;
        }
        if let Some(net) = &self.hanzo_mainnet {
            out.serialize_entry("hanzo_mainnet", net)?;
        }
        if let Some(q) = &self.qchain {
            out.serialize_entry("qchain", q)?;
        }
        if let Some(q) = &self.quasar {
            out.serialize_entry("quasar", q)?;
        }
        out.serialize_entry("poai_anchors_status", &self.poai_anchors_status)?;
        if self.poai_anchors_status != CreditWindowStatus::Unavailable {
            out.serialize_entry("poai_anchors", &self.poai_anchors)?;
        }
        out.serialize_entry("governance", &self.governance)?;
        out.end()
    }
}

#[cfg(test)]
#[path = "zoo_chain_tests.rs"]
mod tests;
