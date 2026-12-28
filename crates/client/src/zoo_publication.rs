//! Editorial exports only. The Zoo service independently verifies every
//! measurement, release decision and IAM publication permission.
use super::{
    audit::digest,
    research::{invalid, segment},
    Error, Method, ModelDetailOut, ScopeQuery, Transport, Value, ZooClient,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishClaim {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    pub value: String,
    pub track: String,
    pub methodology: String,
    pub receipt_ref: String,
}

/// An explicit non-empty list replaces the current claim list. Omission
/// preserves it for the same release. Use retract for withdrawal.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishRequest {
    pub subject_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_claims: Option<Vec<PublishClaim>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_gate_receipts: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct PublicationReceipt {
    pub model: String,
    pub subject_digest: Option<String>,
    pub claim_ids: Vec<String>,
    pub retracted_claim: Option<String>,
}

fn text(s: &str, limit: usize) -> bool {
    s.trim() == s
        && s.len() <= limit
        && !s.contains("://")
        && !s.chars().any(|ch| ch.is_control() || "<>@".contains(ch))
}

impl PublishRequest {
    fn normalized(&self) -> Result<Self, Error> {
        let mut req = self.clone();
        req.subject_digest = digest(&req.subject_digest)?;
        if req
            .published_summary
            .as_ref()
            .is_some_and(|s| !text(s, 640))
            || (req.published_claims.is_none()
                && req.published_summary.is_none()
                && req.publish_gate_receipts.is_none())
        {
            return Err(invalid("supply a reviewed editorial decision"));
        }
        if let Some(list) = &mut req.published_claims {
            if !(1..=32).contains(&list.len()) {
                return Err(invalid("supply 1–32 reviewed claims or use retract"));
            }
            let mut seen = HashSet::new();
            for claim in list {
                claim.receipt_ref = digest(&claim.receipt_ref)?;
                if !matches!(
                    claim.track.as_str(),
                    "weight_only" | "architecture" | "efficiency" | "safety"
                ) || !text(&claim.label, 128)
                    || claim.label.is_empty()
                    || !text(&claim.value, 64)
                    || !claim.value.parse::<f64>().is_ok_and(f64::is_finite)
                    || !text(&claim.methodology, 480)
                    || claim.methodology.is_empty()
                    || !seen.insert((&claim.track, &claim.label, &claim.receipt_ref))
                {
                    return Err(invalid("invalid, restricted or duplicate Zoo claim"));
                }
                if let Some(id) = &claim.id {
                    if digest(id)? != *id {
                        return Err(invalid("expected a canonical claim ID"));
                    }
                }
            }
        }
        Ok(req)
    }
}

fn model(reply: &ModelDetailOut, id: &str) -> Result<(), Error> {
    if reply.visibility != "private_included" || reply.model.id != id {
        return Err(invalid("cannot confirm the private Zoo review subject"));
    }
    Ok(())
}

fn reviewed(reply: &ModelDetailOut, id: &str, req: &PublishRequest) -> Result<(), Error> {
    model(reply, id)?;
    let attrs = &reply.model.additional;
    let gates = attrs
        .get("gates_summary")
        .ok_or_else(|| invalid("missing gate summary"))?;
    if attrs.get("certified").and_then(Value::as_bool) != Some(true)
        || gates["paired_certified"] != true
        || gates["publication_allowed"] != true
        || gates["subject_digest"] != req.subject_digest
    {
        return Err(invalid(
            "reviewed release no longer matches the paired certification",
        ));
    }
    Ok(())
}

fn published(
    reply: &ModelDetailOut,
    id: &str,
    req: &PublishRequest,
) -> Result<PublicationReceipt, Error> {
    reviewed(reply, id, req)?;
    let err = || {
        invalid("publication response did not match the reviewed decision. Read the model before retrying")
    };
    let publication = reply.model.additional.get("publication").ok_or_else(err)?;
    if publication["subject_digest"] != req.subject_digest
        || req.published_summary.as_ref().is_some_and(|s| {
            publication["published_summary"]
                .as_str()
                .unwrap_or_default()
                != s
        })
        || req
            .publish_gate_receipts
            .is_some_and(|b| publication["publish_gate_receipts"] != b)
    {
        return Err(err());
    }
    let claims = match publication.get("published_claims") {
        None => &[][..],
        Some(value) => value.as_array().ok_or_else(err)?.as_slice(),
    };
    if let Some(requested) = &req.published_claims {
        if requested.len() != claims.len()
            || requested.iter().zip(claims).any(|(c, v)| {
                v["label"] != c.label
                    || v["value"] != c.value
                    || v["track"] != c.track
                    || v["methodology"] != c.methodology
                    || v["receipt_ref"] != c.receipt_ref
                    || c.id.as_ref().is_some_and(|i| v["id"].as_str() != Some(i))
            })
        {
            return Err(err());
        }
    }
    let mut ids = Vec::new();
    for value in claims {
        let claim = value["id"].as_str().ok_or_else(err)?;
        if digest(claim)? != claim || ids.iter().any(|previous| previous == claim) {
            return Err(err());
        }
        ids.push(claim.to_owned());
    }
    Ok(PublicationReceipt {
        model: id.into(),
        subject_digest: Some(req.subject_digest.clone()),
        claim_ids: ids,
        retracted_claim: None,
    })
}

fn claim_id(id: &str) -> Result<&str, Error> {
    if digest(id)? != id {
        return Err(invalid("expected one exact published claim ID"));
    }
    Ok(id)
}

impl<T: Transport> ZooClient<T> {
    fn private_editor(&self, scope: &ScopeQuery) -> Result<(), Error> {
        self.require_iam()?;
        if !scope.include_private {
            return Err(invalid(
                "publication requires an authorized private Zoo review. Use --include-private",
            ));
        }
        Ok(())
    }

    /// Export only the specified reviewed claims for an approved model revision.
    pub async fn publish(
        &self,
        id: &str,
        request: &PublishRequest,
        scope: &ScopeQuery,
    ) -> Result<PublicationReceipt, Error> {
        self.private_editor(scope)?;
        let path = format!("/v1/zoo/models/{}/publish", segment(id)?);
        let req = request.normalized()?;
        reviewed(&self.model(id, scope).await?, id, &req)?;
        let body =
            serde_json::to_value(&req).map_err(|source| Error::Decode { status: 0, source })?;
        let reply = self
            .send_json(Method::POST, &path, &[], Some(body), scope.org.as_deref())
            .await?;
        published(&reply, id, &req)
    }

    /// Withdraw a single claim, invalidating the public projection. Avoid
    /// requiring a fresh Science evaluation to revoke a publication.
    pub async fn retract(
        &self,
        id: &str,
        claim: &str,
        scope: &ScopeQuery,
    ) -> Result<PublicationReceipt, Error> {
        self.private_editor(scope)?;
        let path = format!(
            "/v1/zoo/models/{}/publish/{}",
            segment(id)?,
            claim_id(claim)?
        );
        let reply = self
            .send_json(Method::DELETE, &path, &[], None, scope.org.as_deref())
            .await?;
        model(&reply, id)?;
        let err = || {
            invalid("cannot confirm withdrawal. Inspect the current publication before retrying")
        };
        let state = reply.model.additional.get("publication").ok_or_else(err)?;
        if state["updated_at"].as_str().is_none_or(str::is_empty)
            || state.get("subject_digest").is_some_and(|v| v != "")
        {
            return Err(err());
        }
        let mut ids = Vec::new();
        if let Some(remaining) = state.get("published_claims") {
            for row in remaining.as_array().ok_or_else(err)? {
                let saved = claim_id(row["id"].as_str().ok_or_else(err)?)?;
                if saved == claim {
                    return Err(err());
                }
                ids.push(saved.to_owned());
            }
        }
        Ok(PublicationReceipt {
            model: id.into(),
            subject_digest: None,
            claim_ids: ids,
            retracted_claim: Some(claim.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_publication_fields_and_unbounded_withdrawals() {
        for field in [
            "certified",
            "weights",
            "publisher",
            "owner",
            "status",
            "agent_id",
        ] {
            let body = serde_json::json!({"subject_digest":"",(field):true});
            assert!(serde_json::from_value::<PublishRequest>(body).is_err());
        }
        for id in ["all", "", "../claims", "private", "*", "01"] {
            assert!(claim_id(id).is_err());
        }
    }

    #[test]
    fn editorial_inputs_are_exact_and_private_tracks_stay_out() {
        let checksum = "01".repeat(32);
        let claim = PublishClaim {
            id: None,
            label: "suite / metric".into(),
            track: "weight_only".into(),
            value: "0".into(),
            methodology: "Evaluation protocol".into(),
            receipt_ref: format!("sha256:{checksum}"),
        };
        let mut req = PublishRequest {
            subject_digest: checksum.clone(),
            published_claims: Some(vec![claim.clone()]),
            published_summary: None,
            publish_gate_receipts: None,
        };
        let rows = req.normalized().unwrap().published_claims.unwrap();
        assert_eq!(rows[0].receipt_ref, checksum);
        req.published_claims = Some(vec![claim.clone(), claim.clone()]);
        assert!(req.normalized().is_err());
        req.published_claims = Some(vec![]);
        assert!(req.normalized().is_err());
        for track in ["adaptive_zen8", "unreviewed"] {
            req.published_claims = Some(vec![PublishClaim {
                track: track.into(),
                ..claim.clone()
            }]);
            assert!(req.normalized().is_err());
        }
        req.published_claims = None;
        assert!(req.normalized().is_err());
    }
}
