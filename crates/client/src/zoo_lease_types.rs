//! Typed request & response models for atomic generation leases
//! (`claim` / `renew` / `release` with TTL + fencing token + optional `--track`)
//! and the per-weight Release Audit Matrix (`release-index`, `audit`, `confirm`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::zoo_types::null_as_default;

// ── Atomic Generation Leases ─────────────────────────────────────────────────

/// Active or newly granted atomic generation lease with monotonic fencing token.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenerationLease {
    #[serde(default, deserialize_with = "null_as_default")]
    pub family: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub species: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub generation: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub track: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub holder: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub work: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub node: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub job_id: String,
    #[serde(default)]
    pub fencing_token: u64,
    #[serde(default, alias = "ttl")]
    pub ttl_seconds: u64,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub claimed_at: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub renewed_at: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub expires_at: String,
    #[serde(default)]
    pub active: bool,
}

/// Request body for `POST /v1/zoo/families/{family}/generations/{gen}/claim`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimLeaseRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

/// Request body for `POST /v1/zoo/families/{family}/generations/{gen}/renew`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RenewLeaseRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    pub fencing_token: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
}

/// Request body for `POST /v1/zoo/families/{family}/generations/{gen}/release`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseLeaseRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fencing_token: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

/// Response returned by `claim`, `renew`, and `release`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaseOut {
    #[serde(default, deserialize_with = "null_as_default")]
    pub visibility: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<GenerationLease>,
    #[serde(default)]
    pub fencing_token: u64,
}

// ── Per-Weight Release Audit Matrix ──────────────────────────────────────────

/// Query filters for `GET /v1/zoo/release-index`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseIndexQuery {
    pub species: Option<String>,
    pub family: Option<String>,
    pub confirmed: Option<bool>,
    pub org: Option<String>,
    pub include_private: bool,
}

/// One per-weight audit row in the Release Audit Matrix.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseAuditRecord {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub family: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub species: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub generation: String,
    #[serde(
        default,
        rename = "artifact_key",
        alias = "artifact",
        deserialize_with = "null_as_default"
    )]
    pub artifact: String,
    #[serde(default)]
    pub evidence_digest: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub hf_revision: String,
    #[serde(default)]
    pub confirmed_sha256: String,
    #[serde(default)]
    pub sha_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub format: String,
    #[serde(default, alias = "repo", deserialize_with = "null_as_default")]
    pub hf_repo: String,
    #[serde(
        default,
        rename = "weight_sha256",
        alias = "sha256",
        deserialize_with = "null_as_default"
    )]
    pub sha256: String,
    #[serde(
        default,
        alias = "hf_sha",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub hf_sha256: String,
    #[serde(
        default,
        rename = "hf_sha256_match",
        alias = "hf_match",
        skip_serializing_if = "Option::is_none"
    )]
    pub hf_match: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub gate_program: String,
    #[serde(default)]
    pub gates_passed: i64,
    #[serde(default)]
    pub gates_total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_tok_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_vram_gib: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub track: String,
    #[serde(
        default,
        skip_serializing_if = "Map::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub checks: Map<String, Value>,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub confirmed_by: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub confirmed_at: String,
    #[serde(
        default,
        alias = "note",
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub confirm_note: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    #[serde(rename = "updated_by", alias = "actor")]
    pub actor: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseIndexSummary {
    #[serde(default, alias = "total_artifacts")]
    pub total: usize,
    #[serde(default, alias = "confirmed_artifacts")]
    pub confirmed: usize,
    #[serde(default)]
    pub ready_artifacts: usize,
    #[serde(default)]
    pub failing_artifacts: usize,
    #[serde(default)]
    pub stale_artifacts: usize,
    #[serde(default)]
    pub pending_artifacts: usize,
    #[serde(default)]
    pub audited_artifacts: usize,
    #[serde(default)]
    pub active_leases: usize,
    #[serde(default)]
    pub branch_tracks: usize,
    #[serde(default)]
    pub unconfirmed: usize,
    #[serde(default)]
    pub hf_matched: usize,
}

/// Response returned by `GET /v1/zoo/release-index`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseIndexOut {
    #[serde(default, deserialize_with = "null_as_default")]
    pub visibility: String,
    #[serde(default, deserialize_with = "release_rows")]
    pub data: Vec<ReleaseAuditRecord>,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub summary: ReleaseIndexSummary,
}

// The release index wraps each audit with display metadata. Older
// deployments returned the audit directly.
fn release_rows<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<ReleaseAuditRecord>, D::Error> {
    let rows = Option::<Vec<Value>>::deserialize(de)?.unwrap_or_default();
    rows.into_iter()
        .map(|mut row| {
            let nested = row.as_object_mut().and_then(|obj| obj.remove("audit"));
            if let Some(audit) = nested {
                for key in ["family", "generation", "species"] {
                    if let Some(expected) = row.get(key) {
                        if audit.get(key) != Some(expected) {
                            return Err(serde::de::Error::custom("audit index identity mismatch"));
                        }
                    }
                }
                row = audit;
            }
            let audit: ReleaseAuditRecord =
                serde_json::from_value(row).map_err(serde::de::Error::custom)?;
            if audit.artifact.is_empty() {
                return Err(serde::de::Error::custom("missing audit artifact key"));
            }
            Ok(audit)
        })
        .collect()
}

/// Request body for `POST /v1/zoo/families/{family}/generations/{gen}/audits`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RecordAuditRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(rename = "artifact_key", alias = "artifact")]
    pub artifact: String,
    #[serde(rename = "weight_sha256", alias = "sha256")]
    pub sha256: String,
    pub hf_revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates_passed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gates_total: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_tok_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_vram_gib: Option<f64>,
    #[serde(
        default,
        rename = "hf_sha256_match",
        alias = "hf_match",
        skip_serializing_if = "Option::is_none"
    )]
    pub hf_match: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
}

/// Request body for `POST /v1/zoo/families/{family}/generations/{gen}/confirm`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfirmAuditRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(rename = "artifact_key", alias = "artifact")]
    pub artifact: String,
    #[serde(rename = "weight_sha256", alias = "sha256")]
    pub sha256: String,
    pub evidence_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(
        rename = "confirmed",
        serialize_with = "confirmation",
        deserialize_with = "revocation"
    )]
    pub revoke: Option<bool>,
}

fn confirmation<S: serde::Serializer>(revoke: &Option<bool>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_bool(!revoke.unwrap_or(false))
}

fn revocation<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(|confirmed| Some(!confirmed))
}

/// Response returned by `POST .../audits` and `POST .../confirm`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AuditOut {
    #[serde(default, deserialize_with = "null_as_default")]
    pub visibility: String,
    #[serde(default)]
    pub audit: ReleaseAuditRecord,
}
