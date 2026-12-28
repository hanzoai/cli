//! A reviewer pins both digests. Re-read the authorized revision before
//! submitting that decision. The server independently checks for changes.
use super::{
    research::{invalid, segment},
    AuditOut, ConfirmAuditRequest, Error, GenerationDetailOut, Method, RecordAuditRequest,
    ScopeQuery, Transport, Value, ZooClient,
};
use crate::zoo_types::ReleaseAuditRecord;
use serde_json::json;

pub(super) fn digest(raw: &str) -> Result<String, Error> {
    let lower = raw.trim().to_ascii_lowercase();
    let s = lower.strip_prefix("sha256:").unwrap_or(&lower);
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("supply a complete SHA-256 digest"));
    }
    Ok(s.to_owned())
}

fn revision(raw: &str) -> Result<(), Error> {
    if !matches!(raw.len(), 40 | 64) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(
            "supply a pinned 40 or 64 digit hexadecimal repository revision",
        ));
    }
    Ok(())
}

fn coordinate(artifact: &str) -> Result<(String, &str, String), Error> {
    let (format, repo) = artifact
        .trim()
        .split_once(':')
        .ok_or_else(|| invalid("expected format:repository"))?;
    let format = format
        .trim()
        .to_lowercase()
        .replace(' ', "-")
        .replace("gguf-ptq1_0", "ptq1_0");
    if format.is_empty()
        || repo.is_empty()
        || repo.contains(':')
        || repo.chars().any(char::is_whitespace)
    {
        return Err(invalid("invalid audit format or repository"));
    }
    let key = format!("{format}:{}", repo.to_lowercase());
    Ok((format, repo, key))
}

fn report(req: &RecordAuditRequest) -> Result<Value, Error> {
    let (format, repo, key) = coordinate(&req.artifact)?;
    revision(&req.hf_revision)?;
    let sha = digest(&req.sha256)?;
    let mut body =
        serde_json::to_value(req).map_err(|source| Error::Decode { status: 0, source })?;
    body["visibility"] = json!("private");
    body["artifact_key"] = json!(key);
    body["format"] = json!(format);
    body["hf_repo"] = json!(repo);
    body["weight_sha256"] = json!(sha);
    let checks = body
        .get_mut("checks")
        .and_then(Value::as_object_mut)
        .filter(|map| !map.is_empty())
        .ok_or_else(|| invalid("supply measured audit checks"))?;
    for (key, check) in checks {
        if !matches!(
            key.as_str(),
            "identity"
                | "propaganda"
                | "privacy"
                | "safety"
                | "benchmarks"
                | "performance"
                | "checksum_provenance"
        ) {
            return Err(invalid("unknown audit check"));
        }
        let state = check
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("an audit check requires a status"))?
            .trim()
            .to_lowercase();
        let measured = check
            .get("measured_sha256")
            .map(|v| digest(v.as_str().unwrap_or_default()))
            .transpose()?;
        let receipt = check
            .get("receipt_url")
            .map(|v| digest(v.as_str().unwrap_or_default()))
            .transpose()?;
        match state.as_str() {
            "reported" | "pass" => {
                if measured.as_ref() != Some(&sha) || receipt.is_none() {
                    return Err(invalid("a passing report requires the matching measured SHA-256 and a Science receipt digest"));
                }
                check["status"] = json!("reported");
            }
            "pending" | "stale" | "fail" => {}
            _ => return Err(invalid("invalid audit check status")),
        }
        if let Some(sha) = measured {
            check["measured_sha256"] = json!(sha)
        }
        if let Some(sha) = receipt {
            check["receipt_url"] = json!(format!("sha256:{sha}"))
        }
    }
    Ok(body)
}

fn same_record(
    a: &ReleaseAuditRecord,
    family: &str,
    generation: &str,
    key: &str,
    sha: &str,
) -> bool {
    a.family.eq_ignore_ascii_case(family)
        && a.generation.eq_ignore_ascii_case(generation)
        && a.visibility == "private"
        && a.artifact == key
        && a.sha256 == sha
}

fn reviewed<'a>(
    detail: &'a GenerationDetailOut,
    family: &str,
    gen: &str,
    req: &ConfirmAuditRequest,
) -> Result<&'a ReleaseAuditRecord, Error> {
    let (_, _, key) = coordinate(&req.artifact)?;
    let sha = digest(&req.sha256)?;
    let evidence = digest(&req.evidence_digest)?;
    let revoke = req.revoke.unwrap_or(false);
    if detail.visibility != "private_included"
        || !detail.family.eq_ignore_ascii_case(family)
        || !detail.generation.id.eq_ignore_ascii_case(gen)
    {
        return Err(invalid(
            "generation did not match the private review request",
        ));
    }
    let mut rows = detail.audits.iter().filter(|a| a.artifact == key);
    let row = rows
        .next()
        .ok_or_else(|| invalid("no reviewable audit for the requested artifact"))?;
    if rows.next().is_some()
        || !same_record(row, family, gen, &key, &sha)
        || row.evidence_digest != evidence
        || row.confirmed != revoke
        || row.status != if revoke { "confirmed" } else { "ready" }
        || revoke && row.confirmed_sha256 != sha
    {
        return Err(invalid("audit missing, ambiguous, changed or ineligible. Read the private generation and review again"));
    }
    revision(&row.hf_revision)?;
    Ok(row)
}

fn decision(req: &ConfirmAuditRequest, row: &ReleaseAuditRecord) -> Value {
    let mut body = json!({
        "artifact_key":row.artifact,"weight_sha256":row.sha256,
        "evidence_digest":row.evidence_digest,"confirmed":!req.revoke.unwrap_or(false),
    });
    if let Some(org) = &req.org {
        body["org"] = json!(org)
    }
    if let Some(note) = &req.note {
        body["note"] = json!(note)
    }
    body
}

impl<T: Transport> ZooClient<T> {
    /// Submit reported checks. Only Science can verify those checks.
    pub async fn record_audit(
        &self,
        family: &str,
        gen: &str,
        req: &RecordAuditRequest,
    ) -> Result<AuditOut, Error> {
        self.require_iam()?;
        let path = format!(
            "/v1/zoo/families/{}/generations/{}/audits",
            segment(family)?,
            segment(gen)?
        );
        let mut payload = req.clone();
        payload.org = self.effective_org(req.org.as_deref()).map(str::to_owned);
        let body = report(&payload)?;
        let (_, _, key) = coordinate(&req.artifact)?;
        let sha = digest(&req.sha256)?;
        let result: AuditOut = self
            .send_json(Method::POST, &path, &[], Some(body), payload.org.as_deref())
            .await?;
        if result.visibility != "private_included"
            || !same_record(&result.audit, family, gen, &key, &sha)
            || result.audit.hf_revision != payload.hf_revision
            || result.audit.confirmed
        {
            return Err(invalid(
                "unable to reconcile recorded audit. Read the generation before retrying",
            ));
        }
        Ok(result)
    }

    /// Confirm or revoke a particular private report. The authenticated
    /// reviewer must supply the exact digest they reviewed.
    pub async fn confirm_audit(
        &self,
        family: &str,
        gen: &str,
        req: &ConfirmAuditRequest,
    ) -> Result<AuditOut, Error> {
        self.require_iam()?;
        let path = format!(
            "/v1/zoo/families/{}/generations/{}/confirm",
            segment(family)?,
            segment(gen)?
        );
        let scope = ScopeQuery {
            org: self.effective_org(req.org.as_deref()).map(str::to_owned),
            include_private: true,
        };
        let detail = self.generation(family, gen, &scope).await?;
        let row = reviewed(&detail, family, gen, req)?;
        let mut body = decision(req, row);
        if let Some(org) = &scope.org {
            body["org"] = json!(org);
        }
        let result: AuditOut = self
            .send_json(Method::POST, &path, &[], Some(body), scope.org.as_deref())
            .await?;
        let a = &result.audit;
        let expected = !req.revoke.unwrap_or(false);
        if result.visibility != "private_included"
            || !same_record(a, family, gen, &row.artifact, &row.sha256)
            || a.hf_revision != row.hf_revision
            || a.evidence_digest != row.evidence_digest
            || a.confirmed != expected
            || expected
                && (a.confirmed_sha256 != row.sha256
                    || a.status != "confirmed"
                    || a.confirmed_by.is_empty())
            || !expected && (a.status != "ready" || !a.confirmed_sha256.is_empty())
        {
            return Err(invalid(
                "could not verify the recorded decision. Read the generation before retrying",
            ));
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::zoo_types::ReleaseIndexOut;
    // Standard SHA-256 test vectors for empty input and "abc".
    const WEIGHT: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const PROOF: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const KEY: &str = "bf16:org/model";

    #[test]
    fn reporting_requires_pinned_weights_and_a_receipt_for_each_pass() {
        let mut req = RecordAuditRequest {
            artifact: "BF16:Org/Model".into(),
            sha256: WEIGHT.into(),
            hf_revision: "main".into(),
            ..Default::default()
        };
        assert!(report(&req).is_err());
        req.hf_revision = PROOF[..40].into();
        assert!(report(&req).is_err());
        let check = |measured: &str, receipt: &str| {
            json!({"identity":{"status":"pass","measured_sha256":measured,"receipt_url":receipt}})
                .as_object()
                .cloned()
        };
        req.checks = check(WEIGHT, &format!("sha256:{PROOF}"));
        let body = report(&req).unwrap();
        assert_eq!(body["artifact_key"], KEY);
        assert_eq!(body["weight_sha256"], WEIGHT);
        assert_eq!(body["hf_repo"], "Org/Model");
        assert_eq!(body["visibility"], "private");
        assert_eq!(body["checks"]["identity"]["status"], "reported");
        assert!(body.get("artifact").is_none() && body.get("sha256").is_none());
        req.hf_revision = "main".into();
        assert!(report(&req).is_err());
        req.hf_revision = PROOF.into();
        req.checks = check(PROOF, PROOF);
        assert!(report(&req).is_err());
        req.checks = check(WEIGHT, "https://example.invalid");
        assert!(report(&req).is_err());
    }

    #[test]
    fn audit_review_rejects_a_changed_ambiguous_or_out_of_scope_record() {
        let mut req = ConfirmAuditRequest {
            artifact: KEY.into(),
            sha256: WEIGHT.into(),
            evidence_digest: PROOF.into(),
            ..Default::default()
        };
        let mut detail = GenerationDetailOut::default();
        detail.visibility = "private_included".into();
        detail.family = "family".into();
        detail.generation.id = "gen".into();
        assert!(reviewed(&detail, "family", "gen", &req).is_err());
        let row = ReleaseAuditRecord {
            artifact: KEY.into(),
            family: "family".into(),
            generation: "gen".into(),
            visibility: "private".into(),
            sha256: WEIGHT.into(),
            evidence_digest: PROOF.into(),
            status: "ready".into(),
            hf_revision: PROOF.into(),
            ..Default::default()
        };
        detail.audits.push(row.clone());
        let review = |d: &GenerationDetailOut, r: &ConfirmAuditRequest| {
            reviewed(d, "family", "gen", r).map(|a| decision(r, a))
        };
        assert_eq!(
            review(&detail, &req).unwrap(),
            json!({
                "artifact_key":KEY,"weight_sha256":WEIGHT,"evidence_digest":PROOF,"confirmed":true
            })
        );
        assert!(reviewed(&detail, "other", "gen", &req).is_err());
        detail.visibility = "public".into();
        assert!(review(&detail, &req).is_err());
        detail.visibility = "private_included".into();
        detail.audits.push(row.clone());
        assert!(review(&detail, &req).is_err());
        detail.audits.pop();
        for change in [
            ReleaseAuditRecord {
                sha256: PROOF.into(),
                ..row.clone()
            },
            ReleaseAuditRecord {
                evidence_digest: WEIGHT.into(),
                ..row.clone()
            },
            ReleaseAuditRecord {
                visibility: "public".into(),
                ..row.clone()
            },
            ReleaseAuditRecord {
                status: "stale".into(),
                ..row.clone()
            },
        ] {
            detail.audits[0] = change;
            assert!(review(&detail, &req).is_err());
        }
        req.revoke = Some(true);
        detail.audits[0] = row;
        assert!(review(&detail, &req).is_err());
        detail.audits[0].confirmed = true;
        detail.audits[0].status = "confirmed".into();
        assert!(review(&detail, &req).is_err());
        detail.audits[0].confirmed_sha256 = WEIGHT.into();
        assert_eq!(review(&detail, &req).unwrap()["confirmed"], false);
        req.evidence_digest = WEIGHT.into();
        assert!(review(&detail, &req).is_err());
    }

    #[test]
    fn release_index_checks_nested_audit_identity() {
        let mut doc = json!({
            "data":[{"family":"family","generation":"gen","audit":{
                "family":"family","generation":"gen","artifact_key":KEY,"weight_sha256":WEIGHT,
                "evidence_digest":PROOF
            }}], "summary":{"total_artifacts":1}
        });
        let parsed: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
        assert_eq!(parsed.data[0].sha256, WEIGHT);
        assert_eq!(parsed.data[0].evidence_digest, PROOF);
        assert_eq!(parsed.summary.total, 1);
        doc["data"][0]["generation"] = json!("other");
        assert!(serde_json::from_value::<ReleaseIndexOut>(doc).is_err());
    }
}
