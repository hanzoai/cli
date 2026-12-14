//! The Engine verification receipt (`hanzo.verification-receipt/1`).
//!
//! The CLI measures, grades and hashes nothing itself: it parses one receipt the
//! Engine produced, rejects anything malformed or tampered, and reports what the
//! receipt proves. A null field means "not measured" and is never defaulted.

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const SCHEMA: &str = "hanzo.verification-receipt/1";
pub const NOT_MEASURED: &str = "not measured";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    pub version: String,
    pub revision: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub id: String,
    pub weights_sha256: Option<String>,
    pub tokenizer_sha256: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u64>,
    pub weights_scheme: Option<WeightsScheme>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WeightsScheme {
    #[serde(rename = "file")]
    File,
    #[serde(rename = "sharded-manifest")]
    ShardedManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    pub id: String,
    pub dataset_sha256: String,
    pub harness_sha256: String,
    pub items_total: u64,
    pub items_executed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Sampling {
    pub temperature: u64,
    pub max_tokens: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Grader {
    None,
    Exact,
    Regex,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_prompt_tokens: Option<u64>,
    pub ttft_us: Option<u64>,
    pub prefill_us: Option<u64>,
    pub decode_us: Option<u64>,
    pub total_us: u64,
    pub grader: Grader,
    pub correct: Option<bool>,
    pub output_sha256: String,
    /// Raw sample text; present only when requested under the share-raw scope.
    /// Never serialized: it cannot reach stdout or a submission by accident.
    #[serde(default, skip_serializing)]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: String,
    pub engine: Engine,
    pub model: Model,
    pub suite: Suite,
    pub sampling: Sampling,
    pub items: Vec<Item>,
    pub started_at: String,
    pub ended_at: String,
    pub receipt_sha256: String,
}

/// `sha256:` followed by exactly 64 lowercase hex digits. Labels never pass.
pub fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn digest_of(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        crate::commands::participation::hex_lower(&Sha256::digest(bytes))
    )
}

/// Compact JSON with recursively sorted keys.
fn canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical(&m[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// The receipt hash preimage: the body without `receipt_sha256` and `items[].output`.
fn receipt_digest(root: &Map<String, Value>) -> String {
    let mut body = root.clone();
    body.remove("receipt_sha256");
    if let Some(Value::Array(items)) = body.get_mut("items") {
        for it in items {
            if let Value::Object(m) = it {
                m.remove("output");
            }
        }
    }
    let mut s = String::new();
    canonical(&Value::Object(body), &mut s);
    digest_of(s.as_bytes())
}

impl Receipt {
    /// Parse and strictly validate. Raw outputs are kept only when `keep_outputs`.
    pub fn parse(bytes: &[u8], keep_outputs: bool) -> Result<Receipt> {
        let value: Value = serde_json::from_slice(bytes).context("receipt is not valid JSON")?;
        let root = value
            .as_object()
            .ok_or_else(|| anyhow!("receipt is not a JSON object"))?;
        match root.get("schema").and_then(Value::as_str) {
            Some(SCHEMA) => {}
            Some(other) => bail!("unsupported receipt schema {other:?}"),
            None => bail!("receipt has no schema"),
        }
        let mut r: Receipt =
            serde_json::from_value(value.clone()).context("receipt does not match its schema")?;

        for (name, d) in [
            ("suite.dataset_sha256", Some(&r.suite.dataset_sha256)),
            ("suite.harness_sha256", Some(&r.suite.harness_sha256)),
            ("model.weights_sha256", r.model.weights_sha256.as_ref()),
            ("model.tokenizer_sha256", r.model.tokenizer_sha256.as_ref()),
            ("receipt_sha256", Some(&r.receipt_sha256)),
        ] {
            if let Some(d) = d {
                ensure!(is_digest(d), "{name} is not a sha256:<64 hex> digest");
            }
        }
        ensure!(r.suite.items_total > 0, "suite has no items");
        ensure!(
            r.items.len() as u64 == r.suite.items_total
                && r.suite.items_total == r.suite.items_executed,
            "items ({}) / items_total ({}) / items_executed ({}) disagree",
            r.items.len(),
            r.suite.items_total,
            r.suite.items_executed
        );
        ensure!(
            r.sampling.temperature == 0,
            "sampling.temperature must be 0"
        );
        for it in &r.items {
            ensure!(
                is_digest(&it.output_sha256),
                "item {} output_sha256 is not a digest",
                it.id
            );
            ensure!(
                it.grader != Grader::None || it.correct.is_none(),
                "item {} has a verdict but no grader",
                it.id
            );
            if let Some(out) = &it.output {
                ensure!(
                    digest_of(out.as_bytes()) == it.output_sha256,
                    "item {} output does not match output_sha256",
                    it.id
                );
            }
        }
        ensure!(
            receipt_digest(root) == r.receipt_sha256,
            "receipt_sha256 does not match the receipt body (tampered or malformed)"
        );
        if !keep_outputs {
            for it in &mut r.items {
                it.output = None;
            }
        }
        Ok(r)
    }

    /// Missing evidence that bars a run from being qualified. Empty means qualified.
    pub fn missing_evidence(&self) -> Vec<String> {
        let mut m = Vec::new();
        if self.model.weights_sha256.is_none() {
            m.push("model.weights_sha256".to_string());
        }
        if self.model.tokenizer_sha256.is_none() {
            m.push("model.tokenizer_sha256".to_string());
        }
        if self.engine.revision.is_none() {
            m.push("engine.revision".to_string());
        }
        for (field, missing) in [
            ("ttft_us", self.items.iter().any(|i| i.ttft_us.is_none())),
            (
                "prompt_tokens",
                self.items.iter().any(|i| i.prompt_tokens.is_none()),
            ),
            (
                "completion_tokens",
                self.items.iter().any(|i| i.completion_tokens.is_none()),
            ),
        ] {
            if missing {
                m.push(format!("items[].{field}"));
            }
        }
        m
    }

    /// Correct / graded, only over items the grader actually judged.
    pub fn correctness(&self) -> (usize, usize) {
        let graded = self.items.iter().filter(|i| i.correct.is_some()).count();
        let right = self
            .items
            .iter()
            .filter(|i| i.correct == Some(true))
            .count();
        (right, graded)
    }

    /// Mean time to first token in microseconds, only if every item measured it.
    pub fn ttft_us_mean(&self) -> Option<u64> {
        let v: Option<Vec<u64>> = self.items.iter().map(|i| i.ttft_us).collect();
        v.map(|v| v.iter().sum::<u64>() / v.len() as u64)
    }

    /// Decode tokens/s: sum(completion_tokens) / sum(decode_us), only if all measured.
    pub fn decode_tok_per_sec(&self) -> Option<f64> {
        let t: Option<Vec<(u64, u64)>> = self
            .items
            .iter()
            .map(|i| i.completion_tokens.zip(i.decode_us))
            .collect();
        rate(t?.into_iter())
    }

    /// Prefill tokens/s over uncached prompt tokens, only if all measured.
    pub fn prefill_tok_per_sec(&self) -> Option<f64> {
        let t: Option<Vec<(u64, u64)>> = self
            .items
            .iter()
            .map(|i| {
                let fresh = i.prompt_tokens?.checked_sub(i.cached_prompt_tokens?)?;
                Some((fresh, i.prefill_us?))
            })
            .collect();
        rate(t?.into_iter())
    }
}

fn rate(pairs: impl Iterator<Item = (u64, u64)>) -> Option<f64> {
    let (tokens, us) = pairs.fold((0u64, 0u64), |a, p| (a.0 + p.0, a.1 + p.1));
    (us > 0).then(|| tokens as f64 / (us as f64 / 1e6))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub fn d(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    /// Build a signed fixture with `n` items. `edit` may alter the body before sealing.
    pub fn fixture(n: usize, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let items: Vec<Value> = (0..n)
            .map(|i| {
                json!({"id": format!("q{i}"), "prompt_tokens": 20, "completion_tokens": 40,
                "cached_prompt_tokens": 0, "ttft_us": 50_000, "prefill_us": 100_000,
                "decode_us": 800_000, "total_us": 950_000, "grader": "exact",
                "correct": i % 2 == 0, "output_sha256": d('b')})
            })
            .collect();
        let mut v = json!({
            "schema": SCHEMA,
            "engine": {"version": "1.0.0", "revision": "abc123"},
            "model": {"id": "zen7", "weights_sha256": d('1'), "tokenizer_sha256": d('2'),
                "quantization": "q4", "context_length": 8192, "weights_scheme": "file"},
            "suite": {"id": "quick-perf", "dataset_sha256": d('3'), "harness_sha256": d('4'),
                "items_total": n, "items_executed": n},
            "sampling": {"temperature": 0, "max_tokens": 64},
            "items": items,
            "started_at": "2026-01-01T00:00:00Z", "ended_at": "2026-01-01T00:01:00Z"
        });
        edit(&mut v);
        seal(&mut v);
        serde_json::to_vec(&v).unwrap()
    }

    pub fn digest(s: &str) -> String {
        digest_of(s.as_bytes())
    }

    pub fn seal(v: &mut Value) {
        let root = v.as_object_mut().unwrap();
        let h = receipt_digest(root);
        root.insert("receipt_sha256".into(), Value::String(h));
    }

    fn err(b: &[u8]) -> String {
        format!("{:#}", Receipt::parse(b, false).unwrap_err())
    }

    #[test]
    fn suite_size_equals_items_executed_for_24_and_64() {
        for n in [24, 64] {
            let r = Receipt::parse(&fixture(n, |_| {}), false).unwrap();
            assert_eq!(r.items.len(), n);
            assert!(r.missing_evidence().is_empty());
        }
    }

    #[test]
    fn partial_execution_is_rejected() {
        let short = fixture(24, |v| {
            v["items"].as_array_mut().unwrap().pop();
        });
        assert!(err(&short).contains("disagree"));
        let unexecuted = fixture(24, |v| v["suite"]["items_executed"] = json!(23));
        assert!(err(&unexecuted).contains("disagree"));
    }

    #[test]
    fn tampered_receipt_hash_is_rejected() {
        let mut v: Value = serde_json::from_slice(&fixture(24, |_| {})).unwrap();
        v["items"][0]["ttft_us"] = json!(1);
        assert!(err(&serde_json::to_vec(&v).unwrap()).contains("receipt_sha256 does not match"));
    }

    #[test]
    fn unknown_schema_and_unknown_fields_are_rejected() {
        let s = fixture(24, |v| v["schema"] = json!("hanzo.verification-receipt/2"));
        assert!(err(&s).contains("unsupported receipt schema"));
        let u = fixture(24, |v| v["extra"] = json!(1));
        assert!(err(&u).contains("does not match its schema"));
    }

    #[test]
    fn label_looking_digests_are_rejected() {
        for bad in [
            "sha256:abc",
            "zen7",
            "sha256:".to_string().as_str(),
            &"A".repeat(64),
        ] {
            let b = bad.to_string();
            let w = fixture(24, |v| v["model"]["weights_sha256"] = json!(b));
            assert!(err(&w).contains("weights_sha256"), "{bad}");
        }
        let upper = fixture(24, |v| {
            v["suite"]["dataset_sha256"] = json!(format!("sha256:{}", "A".repeat(64)))
        });
        assert!(err(&upper).contains("dataset_sha256"));
        let item = fixture(24, |v| v["items"][3]["output_sha256"] = json!("sha256:abc"));
        assert!(err(&item).contains("output_sha256"));
    }

    #[test]
    fn null_metrics_are_never_defaulted() {
        let b = fixture(24, |v| {
            v["items"][0]["ttft_us"] = Value::Null;
            v["items"][1]["decode_us"] = Value::Null;
            v["items"][2]["cached_prompt_tokens"] = Value::Null;
        });
        let r = Receipt::parse(&b, false).unwrap();
        assert_eq!(r.ttft_us_mean(), None);
        assert_eq!(r.decode_tok_per_sec(), None);
        assert_eq!(r.prefill_tok_per_sec(), None);
        assert!(!r.missing_evidence().is_empty());
        assert!(r
            .missing_evidence()
            .contains(&"items[].ttft_us".to_string()));
    }

    #[test]
    fn rates_derive_from_receipt_integers_only() {
        let r = Receipt::parse(&fixture(24, |_| {}), false).unwrap();
        assert_eq!(r.ttft_us_mean(), Some(50_000));
        // 24*40 tokens over 24*0.8 s = 50 tok/s; 24*20 over 24*0.1 s = 200 tok/s
        assert!((r.decode_tok_per_sec().unwrap() - 50.0).abs() < 1e-9);
        assert!((r.prefill_tok_per_sec().unwrap() - 200.0).abs() < 1e-9);
    }

    #[test]
    fn correctness_comes_only_from_the_grader_verdict() {
        let b = fixture(24, |v| {
            for (i, it) in v["items"].as_array_mut().unwrap().iter_mut().enumerate() {
                if i >= 20 {
                    it["grader"] = json!("none");
                    it["correct"] = Value::Null;
                }
            }
        });
        let r = Receipt::parse(&b, false).unwrap();
        assert_eq!(
            r.correctness(),
            (10, 20),
            "ungraded items are neither right nor wrong"
        );
        assert!(r.items[23].correct.is_none());
        let bad = fixture(24, |v| v["items"][0]["grader"] = json!("none"));
        assert!(err(&bad).contains("verdict but no grader"));
    }

    #[test]
    fn missing_evidence_blocks_qualification() {
        let b = fixture(24, |v| {
            v["model"]["weights_sha256"] = Value::Null;
            v["engine"]["revision"] = Value::Null;
        });
        let r = Receipt::parse(&b, false).unwrap();
        assert_eq!(
            r.missing_evidence(),
            vec!["model.weights_sha256", "engine.revision"]
        );
    }

    #[test]
    fn outputs_are_dropped_unless_kept_and_must_match_their_digest() {
        let out = "hello";
        let good = digest_of(out.as_bytes());
        let b = fixture(24, |v| {
            v["items"][0]["output"] = json!(out);
            v["items"][0]["output_sha256"] = json!(good);
        });
        assert_eq!(Receipt::parse(&b, false).unwrap().items[0].output, None);
        assert_eq!(
            Receipt::parse(&b, true).unwrap().items[0].output.as_deref(),
            Some("hello")
        );
        let forged = fixture(24, |v| v["items"][0]["output"] = json!(out));
        assert!(err(&forged).contains("does not match output_sha256"));
        let ser = serde_json::to_string(&Receipt::parse(&b, true).unwrap()).unwrap();
        assert!(!ser.contains("hello"), "output must never serialize");
    }
}
