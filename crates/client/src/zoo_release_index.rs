//! A release index is one filtered set of artifacts with two views.
//! Keep the audit nested so its provenance and the row's access scope stay distinct.

use super::{GenerationLease, ReleaseAuditRecord, ReleaseIndexQuery, ReleaseIndexSummary};
use crate::zoo_types::null_as_default;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

impl ReleaseAuditRecord {
    /// Compare the two recorded digests only for a pinned repository revision.
    /// A readiness flag alone cannot establish a match or a mismatch.
    pub fn hf_digest_agreement(&self) -> Option<bool> {
        fn hex(value: &str) -> bool {
            value.bytes().all(|b| b.is_ascii_hexdigit()) && value.bytes().any(|b| b != b'0')
        }
        fn digest(value: &str) -> Option<&str> {
            let value = value.strip_prefix("sha256:").unwrap_or(value);
            (value.len() == 64 && hex(value)).then_some(value)
        }
        if self.hf_repo.is_empty()
            || !matches!(self.hf_revision.len(), 40 | 64)
            || !hex(&self.hf_revision)
        {
            return None;
        }
        Some(digest(&self.sha256)?.eq_ignore_ascii_case(digest(&self.hf_sha256)?))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseIndexEntry {
    pub family: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub family_name: String,
    #[serde(default)]
    pub species: String,
    pub generation: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub generation_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage: String,
    #[serde(default)]
    pub visibility: String,
    pub audit: ReleaseAuditRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<GenerationLease>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub leases: Vec<GenerationLease>,
}

// Legacy callers read fields directly on each row. Borrow the same audit
// the API serializes. Entry visibility still describes the enclosing scope.
impl std::ops::Deref for ReleaseIndexEntry {
    type Target = ReleaseAuditRecord;

    fn deref(&self) -> &Self::Target {
        &self.audit
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ReleaseIndexGroup {
    pub family: String,
    pub family_name: String,
    pub species: String,
    pub entries: Vec<ReleaseIndexEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "IndexDocument")]
pub struct ReleaseIndexOut {
    pub visibility: String,
    pub data: Vec<ReleaseIndexEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_lineage: Option<Vec<ReleaseIndexGroup>>,
    pub total: usize,
    pub summary: ReleaseIndexSummary,
}

#[derive(Deserialize)]
struct IndexDocument {
    #[serde(default)]
    visibility: String,
    #[serde(deserialize_with = "null_as_default")]
    data: Vec<Value>,
    #[serde(default)]
    by_lineage: Option<Vec<ReleaseIndexGroup>>,
    #[serde(default)]
    total: Option<usize>,
    #[serde(default)]
    summary: Map<String, Value>,
}

impl ReleaseIndexEntry {
    fn read(row: Value, public: bool) -> Result<Self, &'static str> {
        if row.get("audit").is_some() {
            let entry: Self =
                serde_json::from_value(row).map_err(|_| "invalid release index entry")?;
            if entry.family.trim().is_empty() {
                return Err("missing release family");
            }
            return Ok(entry);
        }
        // Older servers sent the audit directly. Only carry over its own metadata.
        let mut audit: ReleaseAuditRecord =
            serde_json::from_value(row).map_err(|_| "invalid release audit")?;
        if public {
            // Older flat responses scoped the entire document and included reviewer names.
            if audit.visibility.is_empty() {
                audit.visibility = "public".into();
            }
            audit.actor.clear();
            audit.confirmed_by.clear();
            audit.confirm_note.clear();
        }
        Ok(Self {
            family: audit.family.clone(),
            species: audit.species.clone(),
            generation: audit.generation.clone(),
            visibility: audit.visibility.clone(),
            audit,
            ..Self::default()
        })
    }

    fn key(&self) -> (&str, &str, &str) {
        (&self.family, &self.generation, &self.audit.artifact)
    }

    fn validate(&self) -> Result<(), &'static str> {
        let a = &self.audit;
        if (self.family.trim().is_empty() && self.species.trim().is_empty())
            || self.generation.is_empty()
            || a.artifact.trim().is_empty()
            || self.family != a.family
            || self.generation != a.generation
            || self.species != a.species
        {
            return Err("audit index identity mismatch");
        }
        if a.hf_match == Some(true) && a.hf_digest_agreement() == Some(false) {
            return Err("reported HF match conflicts with pinned digests");
        }
        for l in self.lease.iter().chain(&self.leases) {
            if l.family != self.family
                || l.generation != self.generation
                || (!l.species.is_empty() && l.species != self.species)
            {
                return Err("lease index identity mismatch");
            }
        }
        Ok(())
    }

    fn public(&self) -> bool {
        let a = &self.audit;
        // Approval to list beta weights never authorizes private research data.
        let generation = self.generation.trim();
        self.visibility == "public"
            && a.visibility == "public"
            && !self.stage.trim().eq_ignore_ascii_case("private")
            && (!generation.eq_ignore_ascii_case("zen8")
                || super::ZEN8_PUBLIC_REPOS.contains(&a.hf_repo.as_str()))
            && !generation.eq_ignore_ascii_case("ttt")
            && self.lease.is_none()
            && self.leases.is_empty()
            && a.evidence_digest.is_empty()
            && a.reported.is_none()
            && a.actor.is_empty()
            && a.confirmed_by.is_empty()
            && a.confirm_note.is_empty()
            && a.checks.values().all(|v| v.get("receipt_url").is_none())
    }
}

impl TryFrom<IndexDocument> for ReleaseIndexOut {
    type Error = &'static str;

    fn try_from(doc: IndexDocument) -> Result<Self, Self::Error> {
        let data = doc
            .data
            .into_iter()
            .map(|row| ReleaseIndexEntry::read(row, doc.visibility == "public"))
            .collect::<Result<Vec<_>, _>>()?;
        if doc.total.is_some_and(|n| n != data.len()) {
            return Err("invalid release index count");
        }
        let mut rows = BTreeMap::new();
        let mut leases = BTreeSet::new();
        let mut summary = ReleaseIndexSummary::default();
        for row in &data {
            row.validate()?;
            if rows.insert(row.key(), row).is_some() {
                return Err("duplicate release artifact");
            }
            let audit = &row.audit;
            summary.total += 1;
            summary.confirmed += usize::from(audit.confirmed);
            summary.hf_matched += usize::from(audit.hf_match == Some(true));
            summary.audited_artifacts += usize::from(!audit.sha256.is_empty());
            match audit.status.as_str() {
                "pending" => summary.pending_artifacts += 1,
                "ready" => summary.ready_artifacts += 1,
                "stale" => summary.stale_artifacts += 1,
                "failing" => summary.failing_artifacts += 1,
                _ => {}
            }
            for l in row.leases.iter().filter(|l| l.active) {
                if leases.insert((&l.family, &l.generation, &l.track)) {
                    summary.active_leases += 1;
                    summary.branch_tracks += usize::from(!l.track.is_empty());
                }
            }
        }
        summary.unconfirmed = data.len() - summary.confirmed;
        // Summary fields absent on older responses can be counted from complete rows.
        // A supplied zero is a measurement and must agree with this same filtered set.
        let counted = serde_json::to_value(&summary).map_err(|_| "invalid release summary")?;
        for (key, supplied) in doc.summary {
            let canonical = match key.as_str() {
                "total" => "total_artifacts",
                "confirmed" => "confirmed_artifacts",
                other => other,
            };
            if counted.get(canonical).is_some_and(|n| *n != supplied) {
                return Err("release summary disagrees with artifact rows");
            }
        }

        if let Some(groups) = &doc.by_lineage {
            let mut families = BTreeSet::new();
            for group in groups {
                if group.entries.is_empty() || !families.insert(&group.family) {
                    return Err("empty or duplicate release lineage");
                }
                for entry in &group.entries {
                    if entry.family != group.family
                        || entry.family_name != group.family_name
                        || entry.species != group.species
                        || rows.remove(&entry.key()) != Some(entry)
                    {
                        return Err("release lineage disagrees with artifact rows");
                    }
                }
            }
            if !rows.is_empty() {
                return Err("incomplete release lineage");
            }
        }
        Ok(Self {
            visibility: doc.visibility,
            total: data.len(),
            data,
            summary,
            by_lineage: doc.by_lineage,
        })
    }
}

impl ReleaseIndexOut {
    pub(crate) fn validate_scope(&self, query: &ReleaseIndexQuery) -> Result<(), &'static str> {
        fn matches_filter(value: Option<&str>, actual: &str) -> bool {
            value
                .map(str::trim)
                .is_none_or(|v| v.is_empty() || v.eq_ignore_ascii_case(actual))
        }
        // IAM may return only the public projection on a request for private rows.
        let public = self.visibility == "public";
        if !(public || (query.include_private && self.visibility == "private_included"))
            || self.data.iter().any(|row| {
                public && !row.public()
                    || query.confirmed.is_some_and(|v| v != row.audit.confirmed)
                    || !matches_filter(query.species.as_deref(), &row.species)
                    || !matches_filter(query.family.as_deref(), &row.family)
            })
        {
            return Err("invalid release index scope or filter");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pending() -> Value {
        let entry = json!({
            "family":"f", "family_name":"F", "species":"s", "generation":"g",
            "generation_name":"G", "visibility":"public", "stage":"public",
            "audit":{"family":"f", "species":"s", "generation":"g", "artifact_key":"a",
                     "visibility":"public", "status":"pending", "hf_sha256_match":false}
        });
        json!({
            "visibility":"public", "total":1, "data":[entry],
            "summary":{"total_artifacts":1, "confirmed_artifacts":0, "pending_artifacts":1},
            "by_lineage":[{"family":"f","family_name":"F","species":"s","entries":[entry]}]
        })
    }

    #[test]
    fn nested_audit_and_lineage_are_one_unconfirmed_artifact() {
        let index: ReleaseIndexOut = serde_json::from_value(pending()).unwrap();
        assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_ok());
        assert_eq!(index.summary.unconfirmed, 1);
        assert_eq!(index.summary.hf_matched, 0);
        let out = serde_json::to_value(index).unwrap();
        assert_eq!(out["summary"]["total_artifacts"], 1);
        assert_eq!(out["summary"]["confirmed_artifacts"], 0);
        assert_eq!(out["data"][0]["audit"]["artifact_key"], "a");
        assert_eq!(out["by_lineage"][0]["entries"], out["data"]);
        assert_eq!(out["data"][0]["stage"], "public");
    }

    #[test]
    fn audit_fields_borrow_the_nested_record_without_duplicating_it() {
        let index: ReleaseIndexOut = serde_json::from_value(pending()).unwrap();
        let entry = &index.data[0];
        let audit: &ReleaseAuditRecord = entry;
        assert!(std::ptr::eq(audit, &entry.audit));
        assert_eq!(entry.artifact, "a");
        assert_eq!(entry.hf_match, Some(false));
        let row = serde_json::to_value(entry).unwrap();
        assert_eq!(row["audit"]["artifact_key"], "a");
        for key in ["artifact_key", "artifact", "hf_sha256_match", "hf_match"] {
            assert!(row.get(key).is_none());
        }
    }

    #[test]
    fn missing_totals_are_counted_but_explicit_zero_is_a_mismatch() {
        let mut doc = pending();
        doc.as_object_mut().unwrap().remove("total");
        doc.as_object_mut().unwrap().remove("summary");
        let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
        assert_eq!((index.total, index.summary.total), (1, 1));
        for summary in [
            json!({"total":0}),
            json!({"total_artifacts":0}),
            json!({"total":0, "total_artifacts":1}),
        ] {
            doc["summary"] = summary;
            let err = serde_json::from_value::<ReleaseIndexOut>(doc.clone()).unwrap_err();
            assert!(err.to_string().contains("release summary disagrees"));
        }
    }

    #[test]
    fn invalid_counts_and_lineage_edges_fail() {
        for (pointer, value) in [
            ("/total", json!(0)),
            ("/summary/total_artifacts", json!(0)),
            ("/summary/confirmed_artifacts", json!(2)),
            ("/summary/pending_artifacts", json!(0)),
            ("/by_lineage", json!([])),
            ("/by_lineage/0/species", json!("other")),
            ("/by_lineage/0/entries/0/audit/status", json!("stale")),
            ("/data/0/audit/generation", json!("other")),
        ] {
            let mut doc = pending();
            *doc.pointer_mut(pointer).unwrap() = value;
            assert!(
                serde_json::from_value::<ReleaseIndexOut>(doc).is_err(),
                "{pointer}"
            );
        }
        let row = pending()["data"][0].clone();
        let duplicate = json!({"data":[row,row]});
        assert!(serde_json::from_value::<ReleaseIndexOut>(duplicate).is_err());
    }

    #[test]
    fn restricted_catalog_rows_cannot_be_relabelled_public() {
        for (generation, stage) in [("zen8", "research"), ("TTT", "staged"), ("g", "private")] {
            let mut doc = pending();
            doc.as_object_mut().unwrap().remove("by_lineage");
            let entry = &mut doc["data"][0];
            entry["generation"] = json!(generation);
            entry["audit"]["generation"] = json!(generation);
            entry["stage"] = json!(stage);
            let index: ReleaseIndexOut = serde_json::from_value(doc).unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
        }
    }

    #[test]
    fn public_scope_checks_both_sides_and_filters() {
        let query = ReleaseIndexQuery::default();
        let mut doc = pending();
        doc.as_object_mut().unwrap().remove("by_lineage");
        for field in ["visibility", "audit"] {
            let mut row = doc.clone();
            if field == "visibility" {
                row["data"][0]["visibility"] = json!("private");
            } else {
                row["data"][0]["audit"]["visibility"] = json!("private");
            }
            let index: ReleaseIndexOut = serde_json::from_value(row).unwrap();
            assert!(index.validate_scope(&query).is_err());
        }
        let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
        for q in [
            ReleaseIndexQuery {
                confirmed: Some(true),
                ..Default::default()
            },
            ReleaseIndexQuery {
                species: Some("other".into()),
                ..Default::default()
            },
            ReleaseIndexQuery {
                family: Some("different".into()),
                ..Default::default()
            },
        ] {
            assert!(index.validate_scope(&q).is_err());
        }
        let private = ReleaseIndexQuery {
            include_private: true,
            ..Default::default()
        };
        assert!(index.validate_scope(&private).is_ok());
        doc["data"][0]["leases"] =
            json!([{"family":"f","generation":"g","track":"t","mode":"branch","active":true}]);
        let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
        assert!(index.validate_scope(&query).is_err());
        assert!(index.validate_scope(&private).is_err());
        doc["visibility"] = json!("private_included");
        doc["data"][0]["visibility"] = json!("private");
        let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
        assert!(index
            .validate_scope(&ReleaseIndexQuery {
                include_private: true,
                ..query
            })
            .is_ok());
        assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
        assert_eq!(index.summary.active_leases, 1);
        assert_eq!(index.summary.branch_tracks, 1);
        assert_eq!(index.data[0].leases[0].mode, "branch");
        doc["data"][0]["leases"][0]["generation"] = json!("other");
        assert!(serde_json::from_value::<ReleaseIndexOut>(doc).is_err());
    }

    #[test]
    fn public_beta_listing_does_not_authorize_private_reports() {
        let mut doc = pending();
        doc.as_object_mut().unwrap().remove("by_lineage");
        doc["data"][0]["generation"] = json!("zen8");
        doc["data"][0]["audit"]["generation"] = json!("zen8");
        for repo in super::super::ZEN8_PUBLIC_REPOS {
            doc["data"][0]["audit"]["hf_repo"] = json!(repo);
            let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_ok());
            assert_eq!(index.summary.confirmed, 0);
            let mut restricted = doc.clone();
            restricted["data"][0]["audit"]["reported"] = json!({});
            let index: ReleaseIndexOut = serde_json::from_value(restricted).unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
        }
    }

    #[test]
    fn legacy_public_audits_do_not_reprint_reviewer_fields() {
        let mut audit = pending()["data"][0]["audit"].take();
        let row = audit.as_object_mut().unwrap();
        row.remove("visibility");
        row.remove("family");
        row.insert("confirmed_by".into(), json!("reviewer"));
        row.insert("actor".into(), json!("writer"));
        let index: ReleaseIndexOut = serde_json::from_value(json!({
            "visibility":"public", "total":1, "data":[audit]
        }))
        .unwrap();
        assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_ok());
        let projected = serde_json::to_value(index).unwrap();
        let audit = &projected["data"][0]["audit"];
        for key in ["confirmed_by", "actor", "updated_by"] {
            assert!(audit.get(key).is_none());
        }
    }

    #[test]
    fn legacy_flat_rows_and_empty_filters_are_distinct() {
        let doc = json!({"visibility":"public", "data":[pending()["data"][0]["audit"]],
            "summary":{"total":1,"confirmed":0}});
        let index: ReleaseIndexOut = serde_json::from_value(doc).unwrap();
        assert_eq!(index.data[0].audit.artifact, "a");
        assert_eq!(index.summary.unconfirmed, 1);
        let empty: ReleaseIndexOut = serde_json::from_value(json!({
            "visibility":"public", "total":0, "summary":{"total_artifacts":0},
            "data":null, "by_lineage":null
        }))
        .unwrap();
        assert!(empty.data.is_empty() && empty.total == 0);
    }
}
