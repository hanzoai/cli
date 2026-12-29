//! Only an enriched Science page can attest a curve suite. The underlying
//! Research listing also contains proposals, interrupted work and baselines.
use super::{find_checkpoint, normalize_sha256_64, Method, PromotionGate, Seam, CURVE_SUITES};
use crate::commands::science_highlevel::run_has_verified_provenance;
use crate::commands::{product::enc, science::target};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};

const RUNG: &str = "zen7_10k";
const PAGE: usize = 200;
const MAX_PAGES: usize = 50;

#[derive(Default)]
struct Evidence {
    total: Option<usize>,
    ids: HashSet<String>,
    cursors: HashSet<String>,
    suites: BTreeSet<String>,
    receipts: HashSet<String>,
    checkpoint: Option<String>,
    canary_drift_pp: Option<f64>,
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.trim() == *s)
        .with_context(|| format!("invalid Science {key}"))
}

fn verified(record: &Value) -> bool {
    record["qualification_status"] == "qualified_verified"
        && ["unchecked_claims", "anti_forgery_reasons"]
            .iter()
            .all(|key| {
                record
                    .get(*key)
                    .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
            })
}

impl Evidence {
    fn read_page(&mut self, resp: &Value, study: &str) -> Result<Option<String>> {
        ensure!(
            resp["source"] == "/v1/research/runs",
            "Science runs source missing or inconsistent"
        );
        let page = &resp["upstream"];
        ensure!(
            [page, resp]
                .iter()
                .all(|p| ["partial", "truncated", "has_more"]
                    .iter()
                    .all(|k| !p.get(*k).is_some_and(|v| v != false))),
            "incomplete Science runs response"
        );
        let total: usize = page["total"]
            .as_u64()
            .context("Science runs total missing")?
            .try_into()?;
        ensure!(
            total <= PAGE * MAX_PAGES && *self.total.get_or_insert(total) == total,
            "Science scope changed or exceeds the curve read limit"
        );
        let next = match page.get("next") {
            None => None,
            Some(Value::String(s)) if s.is_empty() => None,
            Some(Value::String(s)) if s.trim() == s && self.cursors.insert(s.clone()) => {
                Some(s.clone())
            }
            _ => bail!("malformed or repeated Science cursor"),
        };
        // A valid empty Research slice can be null. Absent data cannot.
        let rows = match page.get("data") {
            Some(Value::Null) if total == 0 && next.is_none() => &[][..],
            Some(Value::Array(v)) => v.as_slice(),
            _ => bail!("Science runs returned no valid data page"),
        };
        ensure!(
            rows.len() <= PAGE && (!rows.is_empty() || total == 0),
            "Science page size mismatch"
        );
        let rung = find_checkpoint(RUNG)?;
        for row in rows {
            let id = text(row, "id")?;
            let project = text(row, "project")?;
            ensure!(
                self.ids.insert(id.to_owned()) && row["study"] == study && project == "default",
                "duplicate or out-of-scope Science run"
            );
            let meta = &resp["run_meta"][id];
            if row["kind"] != "eval"
                || row["baseline"] != false
                || row["completion"] != "complete"
                || !target::active(row)
                || !(target::matches(row, rung.id) || target::matches(row, rung.model_ref))
                || !verified(row)
            {
                continue;
            }
            let suite = text(row, "benchmark")?;
            if !CURVE_SUITES.contains(&suite) {
                continue;
            }
            let n = row["questions"]
                .as_u64()
                .context("missing question count")?;
            ensure!(
                meta["run_id"] == id
                    && meta["kind"] == "eval"
                    && verified(meta)
                    && row["hypothesis_id"] == text(meta, "hypothesis_id")?
                    && target::accuracy(row).is_some()
                    && target::dataset(row).is_some()
                    && run_has_verified_provenance(row)
                    && row["answered"] == n
                    && row["total_samples"] == n
                    && n > 0
                    && row["infra_errors"] == 0,
                "inconsistent Science qualification evidence for {suite}"
            );
            let checkpoint = normalize_sha256_64(text(row, "checkpoint_sha256")?, "checkpoint")?;
            ensure!(
                target::checkpoint(row) == Some(checkpoint.as_str()),
                "inconsistent checkpoint identity"
            );
            for m in row["measures"]
                .as_array()
                .context("missing suite measurements")?
            {
                if m["metric"] == "protected_canary_drift_pp" {
                    let d = m["value"]
                        .as_f64()
                        .filter(|v| v.is_finite() && v.abs() <= 100.)
                        .context("invalid protected canary drift")?;
                    self.canary_drift_pp =
                        Some(self.canary_drift_pp.unwrap_or_default().max(d.abs()));
                }
            }
            let receipt = normalize_sha256_64(text(row, "receipt_sha256")?, "receipt")?;
            ensure!(
                normalize_sha256_64(text(row, "version")?, "version")? == checkpoint
                    && self.checkpoint.get_or_insert_with(|| checkpoint.clone()) == &checkpoint
                    && self.receipts.insert(receipt)
                    && self.suites.insert(suite.to_owned()),
                "ambiguous curve checkpoint, suite or receipt"
            );
        }
        ensure!(
            self.ids.len() <= total && (self.ids.len() < total) == next.is_some(),
            "Science cursor disagrees with total"
        );
        Ok(next)
    }
}

pub(crate) async fn fetch_promotion_gate(
    seam: &Seam,
    study: &str,
    drift: Option<f64>,
) -> Result<PromotionGate> {
    ensure!(
        !study.trim().is_empty() && study.trim() == study,
        "expected one study ID"
    );
    // Only measurements on qualified, checkpoint-bound suites can establish drift.
    ensure!(drift.is_none_or(|v| v.is_finite()), "invalid canary drift");
    let mut evidence = Evidence::default();
    let mut cursor = None::<String>;
    for _ in 0..MAX_PAGES {
        let mut query = vec![
            format!("study={}", enc(study)),
            "project=default".into(),
            format!("limit={PAGE}"),
        ];
        if let Some(ref c) = cursor {
            query.push(format!("cursor={}", enc(c)));
        }
        let result = seam
            .send_json(
                Method::GET,
                "/v1/science/runs",
                &query,
                None,
                "fetch qualified curve runs",
            )
            .await?;
        cursor = evidence.read_page(&result, study)?;
        if cursor.is_none() {
            return Ok(PromotionGate {
                zen7_10k_evaluated: !evidence.suites.is_empty(),
                evaluated_suites: evidence.suites.into_iter().collect(),
                protected_canary_drift_pp: evidence
                    .canary_drift_pp
                    .map(|d| d.max(drift.unwrap_or_default().abs())),
            });
        }
    }
    bail!("Science run listing exceeded the curve read limit")
}
