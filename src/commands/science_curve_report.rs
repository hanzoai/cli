//! Direct curve measurements are private diagnostics. Only Cloud Eval can
//! issue a scored run. A Research artifact acknowledgment covers bytes alone.

use super::sha256_hex;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{io::Write, path::Path};

pub(super) struct Report {
    pub summary: Value,
    pub bytes: Vec<u8>,
    pub digest: String,
    pub request: Value,
}

impl Report {
    pub fn new(measurement: &Value, local_bytes: &[u8]) -> Result<Self> {
        // Do not forward raw items, completions, execution details or IDs from
        // the worker. The file digest binds this summary to the local evidence.
        let summary = json!({
            "schema": "hanzo.curve-report/1",
            "run_id": measurement["run_id"],
            "study_id": measurement["study_id"],
            "benchmark_id": measurement["benchmark_id"],
            "candidate_id": measurement["candidate_id"],
            "mode": "exploratory",
            "qualification_status": "unverified_exploratory",
            "publishable": false,
            "trainable": false,
            "checkpoint_sha256": measurement["engine_identity"]["base_model_sha256"],
            "identity_sha256": measurement["engine_identity"]["identity_sha256"],
            "weights_sha256": measurement["engine_identity"]["weights_sha256"],
            "weights_scheme": measurement["engine_identity"]["weights_scheme"],
            "binary_sha256": measurement["engine_identity"]["binary_sha256"],
            "tokenizer_sha256": measurement["engine_identity"]["tokenizer_sha256"],
            "protocol_sha256": sha256_hex(&serde_json::to_vec(&(
                &measurement["schema"], &measurement["grading_digest"],
                &measurement["arm_spec"], &measurement["exclusion_manifest"]
            ))?),
            "local_sha256": sha256_hex(local_bytes),
            "completion": measurement["completion"],
            "planned": measurement["planned"],
            "failure": measurement["failure"],
            "n": measurement["n"],
            "passed": measurement["passed"],
            "pass_rate": measurement["pass_rate"],
            "wilson_95_ci": measurement["wilson_95_ci"],
            "first_answer_ms_p50": measurement["first_answer_ms_p50"],
            "throughput_tok_s_mean": measurement["throughput_tok_s_mean"],
            "wall_ms_total": measurement["wall_ms_total"],
            "execution_evidence_complete": measurement["execution_evidence_complete"],
            "mcnemar": measurement["mcnemar"].as_object().map(|p| json!({
                "n": p.get("n"), "n10": p.get("n10"), "n01": p.get("n01"),
                "ties": p.get("ties"), "p_value": p.get("p_value"),
                "baseline_sha256": p.get("baseline_sha256"),
                "baseline_candidate_id": p.get("baseline_candidate_id"),
                "baseline_weights_sha256": p.get("baseline_weights_sha256"),
                "same_weights_digest": p.get("same_weights_digest"),
            })),
        });
        let bytes = serde_json::to_vec(&summary)?;
        let digest = sha256_hex(&bytes);
        let request = json!({
            "kind": "report",
            "run_id": measurement["run_id"],
            "artifact_id": format!("curve-{digest}"),
            "visibility": "private",
            "media_type": "application/json",
            "content": STANDARD.encode(&bytes),
            "sha256": digest,
        });
        Ok(Self {
            summary,
            bytes,
            digest,
            request,
        })
    }

    pub fn verify_ack(&self, ack: &Value) -> Result<()> {
        ensure!(
            ack["kind"] == "report"
                && ack["artifact_id"] == self.request["artifact_id"]
                && ack["sha256"] == self.digest
                && ack["content_sha256"] == self.digest
                && ack["ref"] == format!("sha256:{}", self.digest)
                && ack["uncompressed_size"] == self.bytes.len()
                && ack["created"].is_boolean()
                && ack["received_at"].as_u64().is_some_and(|n| n > 0),
            "Research did not acknowledge this report"
        );
        Ok(())
    }
}

pub(super) fn save_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)
        .context("cannot save private curve evidence")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_round_trips_without_raw_evidence() -> Result<()> {
        let measurement = json!({"n":1,"passed":0,"samples":[{"id":"a","output":"private output"}],
            "engine_identity":{"model_id":"private path"},"arm_spec":{"seed":7}});
        let local = serde_json::to_vec_pretty(&measurement)?;
        let report = Report::new(&measurement, &local)?;
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("one measurement.json");
        save_private(&file, &local)?;
        assert!(save_private(&file, &report.bytes).is_err());
        let stored = std::fs::read(&file)?;
        assert_eq!(stored, local);
        let content = STANDARD.decode(report.request["content"].as_str().unwrap())?;
        let summary: Value = serde_json::from_slice(&content)?;
        assert_eq!(summary, report.summary);
        assert_eq!(summary["local_sha256"], sha256_hex(&stored));
        assert_eq!(sha256_hex(&content), report.digest);
        assert!(summary.get("samples").is_none());
        assert!(summary.get("engine_identity").is_none());
        assert!(!summary.to_string().contains("private "));
        assert!(!summary["publishable"].as_bool().unwrap());
        assert!(report.verify_ack(&json!({"created": true})).is_err());
        assert!(report.verify_ack(&json!({"pre_registered": true})).is_err());
        assert!(report.verify_ack(&report.request).is_err());
        Ok(())
    }
}
