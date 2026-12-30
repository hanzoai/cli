//! Reader for the Engine verification receipt, `hanzo.verification-receipt/1`: the single evidence
//! contract the Engine emits. Mirrors hanzoai/engine `hanzo-receipt`; the shared fixtures pin it.
//!
//! Contract
//! - Timing is integer microseconds (`*_us`). A measurement that was not taken is `null`,
//!   never 0. Numbers are non-negative integers no larger than 2^53-1.
//! - Artifact identity is `sha256:<64 lowercase hex>`; a digest ending in 24 zeros is a
//!   placeholder and is rejected. Weights are identified by `weights_sha256` with the
//!   `weights_scheme` that produced it (`file` or `sharded-manifest`); both are `null` when
//!   the Engine did not verify the loaded weights.
//! - Grading: an item with `grader` `none` has `correct` `null`; any other grader has a
//!   boolean. A run is `ungraded` (no item graded), `graded` (all) or `partial`.
//! - Digest: `receipt_sha256` is SHA-256 over the canonical JSON of the receipt without
//!   `receipt_sha256` and without any item `output`. Canonical JSON is compact UTF-8 with
//!   object keys sorted bytewise and integer numbers only. No unknown fields are allowed.
//! - A reader accepts this schema and the legacy `hanzo.open_science.receipt.v1`, which it
//!   maps explicitly (milliseconds to microseconds, absent to `null`) and reports as
//!   unverified. Any other schema is rejected. Writers emit only the canonical schema.
//!
//! Check order, shared by every reader: object, schema, then per block unknown fields,
//! field validity, grading, output digests, accounting, `receipt_sha256` form, and last the
//! digest itself.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const SCHEMA: &str = "hanzo.verification-receipt/1";
pub const LEGACY_SCHEMA: &str = "hanzo.open_science.receipt.v1";
const MAX_SAFE: u64 = (1 << 53) - 1;

/// Why a document was refused. The code is part of the contract and identical in every reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    NotObject,
    SchemaUnknown,
    FieldUnknown,
    FieldInvalid,
    DigestInvalid,
    DigestMismatch,
    GradeMismatch,
    Accounting,
}

impl Reject {
    #[cfg(test)]
    pub fn code(self) -> &'static str {
        match self {
            Reject::NotObject => "not_object",
            Reject::SchemaUnknown => "schema_unknown",
            Reject::FieldUnknown => "field_unknown",
            Reject::FieldInvalid => "field_invalid",
            Reject::DigestInvalid => "digest_invalid",
            Reject::DigestMismatch => "digest_mismatch",
            Reject::GradeMismatch => "grade_mismatch",
            Reject::Accounting => "accounting",
        }
    }
}

type R<T> = Result<T, Reject>;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

pub fn is_digest(s: &str) -> bool {
    match s.strip_prefix("sha256:") {
        Some(h) => {
            h.len() == 64
                && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                && !h.ends_with(&"0".repeat(24))
        }
        None => false,
    }
}

/// A JSON number that is a non-negative integer within 2^53-1. `5.0` and `5e0` count as 5,
/// exactly as in JavaScript, which cannot tell them apart.
pub(super) fn int(v: &Value) -> Option<u64> {
    let Value::Number(n) = v else { return None };
    let x = match n.as_u64() {
        Some(x) => x,
        None => {
            let f = n.as_f64()?;
            if f.fract() != 0.0 || f < 0.0 || f > MAX_SAFE as f64 {
                return None;
            }
            f as u64
        }
    };
    (x <= MAX_SAFE).then_some(x)
}

/// Canonical JSON: compact, keys sorted bytewise, integers only.
pub fn canonical(v: &Value) -> R<String> {
    let mut out = String::new();
    write_canonical(v, &mut out)?;
    Ok(out)
}

fn write_canonical(v: &Value, out: &mut String) -> R<()> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(_) => out.push_str(&int(v).ok_or(Reject::FieldInvalid)?.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).map_err(|_| Reject::FieldInvalid)?)
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(x, out)?;
            }
            out.push(']');
        }
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).map_err(|_| Reject::FieldInvalid)?);
                out.push(':');
                write_canonical(&m[k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// The digest `receipt_sha256` must equal.
pub fn receipt_digest(receipt: &Value) -> R<String> {
    let mut r = receipt.as_object().ok_or(Reject::NotObject)?.clone();
    r.remove("receipt_sha256");
    if let Some(Value::Array(items)) = r.get_mut("items") {
        for item in items {
            if let Value::Object(m) = item {
                m.remove("output");
            }
        }
    }
    Ok(sha256_hex(canonical(&Value::Object(r))?.as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Canonical,
    LegacyCliV1,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Canonical => "canonical",
            Origin::LegacyCliV1 => "legacy-cli-v1",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceItem {
    pub id: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub ttft_us: Option<u64>,
    pub prefill_us: Option<u64>,
    pub decode_us: Option<u64>,
    pub total_us: u64,
    pub correct: Option<bool>,
}

/// What a reader hands to the rest of the program, identical in every language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub origin: Origin,
    /// True only when an Engine receipt's own digest was recomputed and matched.
    pub verified: bool,
    pub model_id: String,
    pub weights_sha256: Option<String>,
    pub tokenizer_sha256: Option<String>,
    pub dataset_sha256: Option<String>,
    pub engine_revision: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u64>,
    pub grading: &'static str,
    pub items: Vec<EvidenceItem>,
    /// `receipt_sha256` for a canonical receipt; for a migrated one, the digest of this view.
    pub digest: String,
}

fn opt(s: &Option<String>) -> Value {
    s.as_ref().map_or(Value::Null, |s| json!(s))
}

impl Evidence {
    fn view(&self, with_digest: bool) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|i| {
                json!({
                    "id": i.id,
                    "prompt_tokens": i.prompt_tokens,
                    "completion_tokens": i.completion_tokens,
                    "ttft_us": i.ttft_us,
                    "prefill_us": i.prefill_us,
                    "decode_us": i.decode_us,
                    "total_us": i.total_us,
                    "correct": i.correct,
                })
            })
            .collect();
        let mut v = json!({
            "origin": self.origin.name(),
            "verified": self.verified,
            "model_id": self.model_id,
            "weights_sha256": opt(&self.weights_sha256),
            "tokenizer_sha256": opt(&self.tokenizer_sha256),
            "dataset_sha256": opt(&self.dataset_sha256),
            "engine_revision": opt(&self.engine_revision),
            "quantization": opt(&self.quantization),
            "context_length": self.context_length,
            "grading": self.grading,
            "items": items,
        });
        if with_digest {
            v["digest"] = json!(self.digest);
        }
        v
    }

    #[cfg(test)]
    /// SHA-256 of the canonical JSON of the whole normalized view, for cross-reader comparison.
    pub fn evidence_sha256(&self) -> String {
        sha256_hex(
            canonical(&self.view(true))
                .expect("view holds only integers")
                .as_bytes(),
        )
    }
}

fn grading(items: &[EvidenceItem]) -> &'static str {
    let graded = items.iter().filter(|i| i.correct.is_some()).count();
    match graded {
        0 => "ungraded",
        n if n == items.len() => "graded",
        _ => "partial",
    }
}

fn unknown(o: &Map<String, Value>, allowed: &[&str]) -> R<()> {
    if o.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(Reject::FieldUnknown);
    }
    Ok(())
}

fn block<'a>(m: &'a Map<String, Value>, key: &str, allowed: &[&str]) -> R<&'a Map<String, Value>> {
    let o = m
        .get(key)
        .and_then(Value::as_object)
        .ok_or(Reject::FieldInvalid)?;
    unknown(o, allowed)?;
    Ok(o)
}

fn get<'a>(o: &'a Map<String, Value>, key: &str) -> R<&'a Value> {
    o.get(key).ok_or(Reject::FieldInvalid)
}

fn text(v: &Value) -> R<&str> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Reject::FieldInvalid)
}

fn text_or_null(v: &Value) -> R<Option<String>> {
    if v.is_null() {
        return Ok(None);
    }
    Ok(Some(text(v)?.to_string()))
}

fn digest_or_null(v: &Value) -> R<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if is_digest(s) => Ok(Some(s.clone())),
        _ => Err(Reject::DigestInvalid),
    }
}

fn digest(v: &Value) -> R<String> {
    digest_or_null(v)?.ok_or(Reject::DigestInvalid)
}

fn count_or_null(v: &Value) -> R<Option<u64>> {
    if v.is_null() {
        return Ok(None);
    }
    int(v).map(Some).ok_or(Reject::FieldInvalid)
}

/// Read a receipt in either accepted schema.
pub fn read(doc: &Value) -> R<Evidence> {
    let o = doc.as_object().ok_or(Reject::NotObject)?;
    match (o.get("schema"), o.get("schema_version")) {
        (Some(Value::String(s)), None) if s == SCHEMA => read_canonical(o),
        (None, Some(Value::String(s))) if s == LEGACY_SCHEMA => read_legacy(o),
        _ => Err(Reject::SchemaUnknown),
    }
}

fn read_canonical(o: &Map<String, Value>) -> R<Evidence> {
    unknown(
        o,
        &[
            "schema",
            "engine",
            "model",
            "suite",
            "sampling",
            "items",
            "started_at",
            "ended_at",
            "receipt_sha256",
        ],
    )?;
    let engine = block(o, "engine", &["version", "revision"])?;
    text(get(engine, "version")?)?;
    let engine_revision = text_or_null(get(engine, "revision")?)?;

    let model = block(
        o,
        "model",
        &[
            "id",
            "weights_sha256",
            "tokenizer_sha256",
            "quantization",
            "context_length",
            "weights_scheme",
        ],
    )?;
    let model_id = text(get(model, "id")?)?.to_string();
    let weights = digest_or_null(get(model, "weights_sha256")?)?;
    let tokenizer = digest_or_null(get(model, "tokenizer_sha256")?)?;
    let quantization = text_or_null(get(model, "quantization")?)?;
    let context_length = count_or_null(get(model, "context_length")?)?;
    if context_length == Some(0) {
        return Err(Reject::FieldInvalid);
    }
    let scheme_present = match get(model, "weights_scheme")? {
        Value::Null => false,
        Value::String(s) if s == "file" || s == "sharded-manifest" => true,
        _ => return Err(Reject::FieldInvalid),
    };
    if weights.is_some() != scheme_present {
        return Err(Reject::FieldInvalid);
    }

    let suite = block(
        o,
        "suite",
        &[
            "id",
            "dataset_sha256",
            "harness_sha256",
            "items_total",
            "items_executed",
        ],
    )?;
    text(get(suite, "id")?)?;
    let dataset = digest(get(suite, "dataset_sha256")?)?;
    digest(get(suite, "harness_sha256")?)?;
    let total = int(get(suite, "items_total")?).ok_or(Reject::FieldInvalid)?;
    let executed = int(get(suite, "items_executed")?).ok_or(Reject::FieldInvalid)?;

    let sampling = block(o, "sampling", &["temperature", "max_tokens"])?;
    if int(get(sampling, "temperature")?) != Some(0) {
        return Err(Reject::FieldInvalid);
    }
    int(get(sampling, "max_tokens")?).ok_or(Reject::FieldInvalid)?;

    let raw_items = get(o, "items")?.as_array().ok_or(Reject::FieldInvalid)?;
    let mut items = Vec::with_capacity(raw_items.len());
    let mut seen = std::collections::HashSet::new();
    for raw in raw_items {
        let it = raw.as_object().ok_or(Reject::FieldInvalid)?;
        unknown(
            it,
            &[
                "id",
                "prompt_tokens",
                "completion_tokens",
                "cached_prompt_tokens",
                "ttft_us",
                "prefill_us",
                "decode_us",
                "total_us",
                "grader",
                "correct",
                "output_sha256",
                "output",
            ],
        )?;
        let id = text(get(it, "id")?)?.to_string();
        count_or_null(get(it, "cached_prompt_tokens")?)?;
        let prompt_tokens = count_or_null(get(it, "prompt_tokens")?)?;
        let completion_tokens = count_or_null(get(it, "completion_tokens")?)?;
        let prefill_us = count_or_null(get(it, "prefill_us")?)?;
        let decode_us = count_or_null(get(it, "decode_us")?)?;
        let ttft_us = count_or_null(get(it, "ttft_us")?)?;
        let total_us = int(get(it, "total_us")?).ok_or(Reject::FieldInvalid)?;
        let grader = get(it, "grader")?.as_str().ok_or(Reject::FieldInvalid)?;
        if !matches!(grader, "none" | "exact" | "regex") {
            return Err(Reject::FieldInvalid);
        }
        let correct = match get(it, "correct")? {
            Value::Null => None,
            Value::Bool(b) => Some(*b),
            _ => return Err(Reject::FieldInvalid),
        };
        if (grader == "none") != correct.is_none() {
            return Err(Reject::GradeMismatch);
        }
        let out_sha = digest(get(it, "output_sha256")?)?;
        if let Some(out) = it.get("output") {
            let s = out.as_str().ok_or(Reject::FieldInvalid)?;
            if sha256_hex(s.as_bytes()) != out_sha {
                return Err(Reject::DigestMismatch);
            }
        }
        if !seen.insert(id.clone()) {
            return Err(Reject::Accounting);
        }
        items.push(EvidenceItem {
            id,
            prompt_tokens,
            completion_tokens,
            ttft_us,
            prefill_us,
            decode_us,
            total_us,
            correct,
        });
    }
    if total < 1 || executed < 1 || executed > total || items.len() as u64 != executed {
        return Err(Reject::Accounting);
    }
    text(get(o, "started_at")?)?;
    text(get(o, "ended_at")?)?;
    let claimed = digest(get(o, "receipt_sha256")?)?;
    if receipt_digest(&Value::Object(o.clone()))? != claimed {
        return Err(Reject::DigestMismatch);
    }
    Ok(Evidence {
        origin: Origin::Canonical,
        verified: true,
        model_id,
        weights_sha256: weights,
        tokenizer_sha256: tokenizer,
        dataset_sha256: Some(dataset),
        engine_revision,
        quantization,
        context_length,
        grading: grading(&items),
        items,
        digest: claimed,
    })
}

/// `hanzo.open_science.receipt.v1` to evidence. Milliseconds become microseconds; an absent
/// measurement stays null. The legacy writer floored every duration at 1 ms and used 0 for
/// "absent", so a 0 is ambiguous and refused. The legacy digest cannot be checked against the
/// samples, so the result is unverified and carries a digest of the migrated view.
fn read_legacy(o: &Map<String, Value>) -> R<Evidence> {
    let model_id = text(get(o, "model")?)?.to_string();
    let prov = get(o, "provenance")?
        .as_object()
        .ok_or(Reject::FieldInvalid)?;
    let field = |k: &str| prov.get(k).unwrap_or(&Value::Null);
    let weights = digest_or_null(field("model_sha256"))?;
    let tokenizer = digest_or_null(field("tokenizer_sha256"))?;
    let dataset = digest_or_null(field("dataset_digest"))?;
    let engine_revision = text_or_null(field("engine_revision"))?;
    let quantization = text_or_null(field("quantization"))?;
    let context_length = match field("context_length") {
        Value::Null => None,
        v => Some(int(v).filter(|&n| n >= 1).ok_or(Reject::FieldInvalid)?),
    };
    let samples = get(o, "samples")?.as_array().ok_or(Reject::FieldInvalid)?;
    let micros = |v: &Value| -> R<u64> {
        let ms = int(v).filter(|&ms| ms >= 1).ok_or(Reject::FieldInvalid)?;
        ms.checked_mul(1000)
            .filter(|&us| us <= MAX_SAFE)
            .ok_or(Reject::FieldInvalid)
    };
    let mut items = Vec::with_capacity(samples.len());
    let mut seen = std::collections::HashSet::new();
    for s in samples {
        let s = s.as_object().ok_or(Reject::FieldInvalid)?;
        let id = text(get(s, "item_id")?)?.to_string();
        let ttft_us = match s.get("ttft_ms") {
            None | Some(Value::Null) => None,
            Some(v) => Some(micros(v)?),
        };
        let total_us = micros(get(s, "total_ms")?)?;
        let correct = match s.get("passed") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            _ => return Err(Reject::FieldInvalid),
        };
        if !seen.insert(id.clone()) {
            return Err(Reject::Accounting);
        }
        let tokens = |k: &str| match s.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => int(v)
                .filter(|&n| n >= 1)
                .map(Some)
                .ok_or(Reject::FieldInvalid),
        };
        let (prompt_tokens, completion_tokens) =
            (tokens("prompt_tokens")?, tokens("completion_tokens")?);
        items.push(EvidenceItem {
            id,
            prompt_tokens,
            completion_tokens,
            ttft_us,
            prefill_us: None,
            decode_us: None,
            total_us,
            correct,
        });
    }
    if items.is_empty() {
        return Err(Reject::Accounting);
    }
    let mut e = Evidence {
        origin: Origin::LegacyCliV1,
        verified: false,
        model_id,
        weights_sha256: weights,
        tokenizer_sha256: tokenizer,
        dataset_sha256: dataset,
        engine_revision,
        quantization,
        context_length,
        grading: grading(&items),
        items,
        digest: String::new(),
    };
    e.digest = sha256_hex(canonical(&e.view(false))?.as_bytes());
    Ok(e)
}

// ---------------------------------------------------------------------------------------------
// Canonical Emitter (mirrors hanzoai/engine `hanzo-receipt::emit`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Grade {
    None,
    Exact(bool),
    Regex(bool),
}

/// One executed item exactly as measured. `None` means not measured.
#[derive(Debug, Clone)]
pub struct Measured {
    pub id: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_prompt_tokens: Option<u64>,
    pub ttft_us: Option<u64>,
    pub prefill_us: Option<u64>,
    pub decode_us: Option<u64>,
    pub total_us: u64,
    pub grade: Grade,
    pub output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeightsScheme {
    File,
    ShardedManifest,
}

#[derive(Debug, Clone)]
pub struct Weights {
    pub sha256: String,
    pub scheme: WeightsScheme,
}

/// A finished verification run. `weights` is `None` unless hashed over actual bytes on disk
/// or reported by a verified engine receipt.
#[derive(Debug, Clone)]
pub struct Run {
    pub engine_version: String,
    pub engine_revision: Option<String>,
    pub model_id: String,
    pub weights: Option<Weights>,
    pub tokenizer_sha256: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u64>,
    pub suite_id: String,
    pub dataset_sha256: String,
    pub harness_sha256: String,
    pub items_total: u64,
    pub max_tokens: u64,
    pub started_at: String,
    pub ended_at: String,
    pub items: Vec<Measured>,
}

/// Build and seal a canonical `hanzo.verification-receipt/1` document.
/// Self-verifies via [`read`] so the emitter cannot produce a document any reader would refuse.
pub fn emit(run: &Run, include_outputs: bool) -> R<Value> {
    let items: Vec<Value> = run
        .items
        .iter()
        .map(|m| {
            let (grader, correct) = match m.grade {
                Grade::None => ("none", Value::Null),
                Grade::Exact(b) => ("exact", json!(b)),
                Grade::Regex(b) => ("regex", json!(b)),
            };
            let mut v = json!({
                "id": m.id,
                "prompt_tokens": m.prompt_tokens,
                "completion_tokens": m.completion_tokens,
                "cached_prompt_tokens": m.cached_prompt_tokens,
                "ttft_us": m.ttft_us,
                "prefill_us": m.prefill_us,
                "decode_us": m.decode_us,
                "total_us": m.total_us,
                "grader": grader,
                "correct": correct,
                "output_sha256": sha256_hex(m.output.as_bytes()),
            });
            if include_outputs {
                v["output"] = json!(m.output);
            }
            v
        })
        .collect();
    let (weights_sha256, weights_scheme) = match &run.weights {
        Some(w) => (
            json!(w.sha256),
            json!(match w.scheme {
                WeightsScheme::File => "file",
                WeightsScheme::ShardedManifest => "sharded-manifest",
            }),
        ),
        None => (Value::Null, Value::Null),
    };
    let mut receipt = json!({
        "schema": SCHEMA,
        "engine": {"version": run.engine_version, "revision": run.engine_revision},
        "model": {
            "id": run.model_id,
            "weights_sha256": weights_sha256,
            "tokenizer_sha256": run.tokenizer_sha256,
            "quantization": run.quantization,
            "context_length": run.context_length,
            "weights_scheme": weights_scheme,
        },
        "suite": {
            "id": run.suite_id,
            "dataset_sha256": run.dataset_sha256,
            "harness_sha256": run.harness_sha256,
            "items_total": run.items_total,
            "items_executed": run.items.len() as u64,
        },
        "sampling": {"temperature": 0, "max_tokens": run.max_tokens},
        "items": items,
        "started_at": run.started_at,
        "ended_at": run.ended_at,
    });
    receipt["receipt_sha256"] = json!(receipt_digest(&receipt)?);
    read(&receipt)?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // sha256 of fixtures/manifest.json in hanzoai/engine hanzo-receipt; bump together with the fixtures.
    const MANIFEST_SHA256: &str =
        "sha256:673fb2282646d7fb58de70a95c690221e66b7c3c68f109c346c8cedfca9e40f7";

    fn dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/receipt")
    }

    #[test]
    fn shared_fixtures_get_the_same_answers_as_the_engine() {
        let manifest = std::fs::read(dir().join("manifest.json")).unwrap();
        assert_eq!(
            sha256_hex(&manifest),
            MANIFEST_SHA256,
            "fixtures are not the pinned set"
        );
        let m: Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(m["schema"], SCHEMA);
        let files = m["files"].as_array().unwrap();
        assert!(files.len() >= 30);
        for f in files {
            let name = f["file"].as_str().unwrap();
            let bytes = std::fs::read(dir().join(name)).unwrap();
            assert_eq!(
                sha256_hex(&bytes),
                f["sha256"].as_str().unwrap(),
                "{name} bytes"
            );
            let got = serde_json::from_slice::<Value>(&bytes)
                .map_err(|_| Reject::NotObject)
                .and_then(|v| read(&v));
            match (f["outcome"].as_str().unwrap(), got) {
                ("accept", Ok(e)) => {
                    assert_eq!(e.origin.name(), f["origin"], "{name}");
                    assert_eq!(e.digest, f["digest"].as_str().unwrap(), "{name}");
                    assert_eq!(e.grading, f["grading"].as_str().unwrap(), "{name}");
                    assert_eq!(
                        e.evidence_sha256(),
                        f["evidence_sha256"].as_str().unwrap(),
                        "{name}"
                    );
                }
                ("reject", Err(r)) => assert_eq!(r.code(), f["code"].as_str().unwrap(), "{name}"),
                (want, got) => panic!("{name}: wanted {want}, got {got:?}"),
            }
        }
    }
}
