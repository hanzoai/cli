//! A release index is one filtered set of artifacts with two views.
//! Keep the audit nested so its provenance and the row's access scope stay distinct.

use super::{GenerationLease, ReleaseAuditRecord, ReleaseIndexQuery, ReleaseIndexSummary};
use crate::zoo_types::null_as_default;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

fn nonzero_hex(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_hexdigit()) && value.bytes().any(|b| b != b'0')
}

impl ReleaseAuditRecord {
    // The public index serves the repository root or a tree at this exact pin.
    fn canonical_hub_link(&self) -> bool {
        let Some((owner, name)) = self.hf_repo.split_once('/') else {
            return false;
        };
        if ![owner, name].iter().all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.contains("..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        }) {
            return false;
        }
        let Some(path) = self
            .hf_url
            .strip_prefix("https://huggingface.co/")
            .and_then(|path| path.strip_prefix(self.hf_repo.as_str()))
        else {
            return false;
        };
        path.is_empty()
            || (self.generation != "zen8"
                && path.strip_prefix("/tree/") == Some(self.hf_revision.as_str())
                && self.pinned_revision())
    }

    fn pinned_revision(&self) -> bool {
        let rev = &self.hf_revision;
        matches!(rev.len(), 40 | 64) && nonzero_hex(rev)
    }

    // Bind exceptional public beta visibility to the catalog's exact format key.
    fn public_identity(&self) -> bool {
        let [bf16, mlx] = super::ZEN8_PUBLIC_REPOS;
        let slug = if self.hf_repo == bf16 {
            "bf16"
        } else if self.hf_repo == mlx {
            "mlx-4-bit"
        } else {
            return ![&self.generation, &self.artifact, &self.hf_repo]
                .iter()
                .any(|value| zen8_reference(value));
        };
        self.generation == "zen8"
            && self.artifact.split_once(':') == Some((slug, self.hf_repo.as_str()))
            && (self.format.is_empty()
                || self.format.to_ascii_lowercase().replace(' ', "-") == slug)
    }

    // Public Cloud responses may include sanitized reviewer fields. Retain
    // the audit outcome and checks without redistributing names or URLs.
    fn omit_review_details(&mut self) {
        self.actor.clear();
        self.confirmed_by.clear();
        self.confirm_note.clear();
        for check in self.checks.values_mut().filter_map(Value::as_object_mut) {
            check.remove("receipt_url");
        }
    }

    /// Compare the two recorded digests only for a pinned repository revision.
    /// A readiness flag alone cannot establish a match or a mismatch.
    pub fn hf_digest_agreement(&self) -> Option<bool> {
        fn digest(value: &str) -> Option<&str> {
            let value = value.strip_prefix("sha256:").unwrap_or(value);
            (value.len() == 64 && nonzero_hex(value)).then_some(value)
        }
        if self.hf_repo.is_empty() || !self.pinned_revision() {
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

// Match Cloud's isZen8Text on generation IDs, artifact keys and Hub repos.
// A slash, dash, underscore or whitespace may separate the name and number.
fn zen8_reference(text: &str) -> bool {
    let text = text.trim().to_ascii_lowercase();
    if text.starts_with("zen8") || text.starts_with("zen-8") || text.starts_with("zen/8") {
        return true;
    }
    text.match_indices("zen").any(|(at, _)| {
        if at > 0 && text.as_bytes()[at - 1].is_ascii_alphanumeric() {
            return false;
        }
        let suffix = &text[at + 3..];
        let number = suffix
            .strip_prefix(['-', '_', '/', ' ', '\t', '\n', '\r', '\x0c'])
            .unwrap_or(suffix);
        suffix
            .strip_prefix("8loop")
            .or_else(|| number.strip_prefix('8'))
            .is_some_and(|rest| {
                !rest
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
            })
    })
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
        // Older flat responses scoped the entire document. The Zen 8 beta
        // requires an explicit public record even on this legacy surface.
        if public && audit.visibility.is_empty() && !zen8_reference(&audit.generation) {
            audit.visibility = "public".into();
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
            && a.public_identity()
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

    fn try_from(mut doc: IndexDocument) -> Result<Self, Self::Error> {
        let public = doc.visibility == "public";
        let mut data = doc
            .data
            .into_iter()
            .map(|row| ReleaseIndexEntry::read(row, public))
            .collect::<Result<Vec<_>, _>>()?;
        if public {
            let grouped = doc
                .by_lineage
                .iter_mut()
                .flatten()
                .flat_map(|group| &mut group.entries);
            for row in data.iter_mut().chain(grouped) {
                row.audit.omit_review_details();
                if !row.public() || !row.audit.canonical_hub_link() {
                    row.audit.hf_url.clear();
                }
            }
        }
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
        // Cloud uses the first nonblank selector, with species taking precedence.
        let filter = [query.species.as_deref(), query.family.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty());
        // IAM may return only the public projection on a request for private rows.
        let public = self.visibility == "public";
        if !(public || (query.include_private && self.visibility == "private_included"))
            || self.data.iter().any(|row| {
                public && !row.public()
                    || query.confirmed.is_some_and(|v| v != row.audit.confirmed)
                    || filter.is_some_and(|name| {
                        ![&row.family, &row.species, &row.family_name]
                            .iter()
                            .any(|v| name.eq_ignore_ascii_case(v))
                    })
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
    fn both_views_omit_reviewer_details_only_in_the_public_projection() {
        let mut doc = pending();
        for p in ["/data/0/audit", "/by_lineage/0/entries/0/audit"] {
            let a = doc.pointer_mut(p).unwrap();
            a["updated_by"] = json!("author");
            a["confirmed_by"] = json!("reviewer");
            a["confirm_note"] = json!("note");
            a["checks"] = json!({"identity":{"status":"pending","receipt_url":"omitted"}});
        }
        let public: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
        public
            .validate_scope(&ReleaseIndexQuery::default())
            .unwrap();
        let projected = serde_json::to_value(public).unwrap();
        for p in ["/data/0/audit", "/by_lineage/0/entries/0/audit"] {
            let a = projected.pointer(p).unwrap();
            for field in ["updated_by", "confirmed_by", "confirm_note"] {
                assert!(a.get(field).is_none());
            }
            assert_eq!(a["checks"]["identity"], json!({"status":"pending"}));
        }
        doc["visibility"] = json!("private_included");
        let private: ReleaseIndexOut = serde_json::from_value(doc).unwrap();
        assert!(private
            .validate_scope(&ReleaseIndexQuery::default())
            .is_err());
        private
            .validate_scope(&ReleaseIndexQuery {
                include_private: true,
                ..Default::default()
            })
            .unwrap();
        let a = &private.data[0].audit;
        assert_eq!(a.actor, "author");
        assert_eq!(a.confirmed_by, "reviewer");
        assert_eq!(a.confirm_note, "note");
        assert_eq!(a.checks["identity"]["receipt_url"], "omitted");
    }

    #[test]
    fn family_filter_accepts_id_name_or_species_with_server_precedence() {
        let mut doc = pending();
        doc.as_object_mut().unwrap().remove("by_lineage");
        doc["data"][0]["family_name"] = json!("Family name");
        let index: ReleaseIndexOut = serde_json::from_value(doc).unwrap();
        for selector in ["F", " family NAME ", "S"] {
            for (species, family) in [(selector, "other"), (" ", selector)] {
                index
                    .validate_scope(&ReleaseIndexQuery {
                        species: Some(species.into()),
                        family: Some(family.into()),
                        ..Default::default()
                    })
                    .unwrap();
            }
        }
        assert!(index
            .validate_scope(&ReleaseIndexQuery {
                species: Some("other".into()),
                family: Some("f".into()),
                ..Default::default()
            })
            .is_err());
    }

    #[test]
    fn public_scope_checks_aliases_across_all_three_identifiers() {
        for alias in [
            "zen-8",
            "Zen/8",
            "ZEn_8",
            "Zen 8",
            "zen8loop",
            "adaptive_zen8",
            "zen8-next",
        ] {
            for field in ["generation", "hf_repo", "artifact_key"] {
                let mut doc = pending();
                doc.as_object_mut().unwrap().remove("by_lineage");
                let row = &mut doc["data"][0];
                if field == "generation" {
                    row["generation"] = json!(alias);
                    row["audit"]["generation"] = json!(alias);
                } else {
                    row["audit"][field] = json!(format!("example/{alias}-next"));
                }
                let index: ReleaseIndexOut = serde_json::from_value(doc).unwrap();
                assert!(
                    index.validate_scope(&ReleaseIndexQuery::default()).is_err(),
                    "{alias} {field}"
                );
            }
        }
        for other in ["frozen8", "other/zen80", "abc-zen7"] {
            assert!(!zen8_reference(other));
        }
    }

    #[test]
    fn public_beta_listing_does_not_authorize_private_reports() {
        let mut doc = pending();
        doc.as_object_mut().unwrap().remove("by_lineage");
        doc["data"][0]["generation"] = json!("zen8");
        doc["data"][0]["audit"]["generation"] = json!("zen8");
        let [bf16, mlx] = super::super::ZEN8_PUBLIC_REPOS;
        for (repo, slug, name) in [(bf16, "bf16", "BF16"), (mlx, "mlx-4-bit", "MLX 4-bit")] {
            let url = format!("https://huggingface.co/{repo}");
            doc["data"][0]["audit"]["hf_repo"] = json!(repo);
            doc["data"][0]["audit"]["hf_url"] = json!(url);
            doc["data"][0]["audit"]["format"] = json!(name);
            doc["data"][0]["audit"]["artifact_key"] = json!(format!("{slug}:{repo}"));
            let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_ok());
            assert_eq!(index.data[0].hf_url, url);
            assert_eq!(index.summary.confirmed, 0);
            let mut ambiguous = doc.clone();
            ambiguous["data"][0]
                .as_object_mut()
                .unwrap()
                .remove("visibility");
            let index: ReleaseIndexOut = serde_json::from_value(ambiguous).unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
            assert!(index.data[0].hf_url.is_empty());
            let mut flat = doc["data"][0]["audit"].clone();
            flat.as_object_mut().unwrap().remove("visibility");
            let index: ReleaseIndexOut = serde_json::from_value(json!({
                "visibility":"public", "data":[flat]
            }))
            .unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
            assert!(index.data[0].hf_url.is_empty());
            let mut restricted = doc.clone();
            restricted["data"][0]["audit"]["reported"] = json!({});
            let index: ReleaseIndexOut = serde_json::from_value(restricted).unwrap();
            assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
            for (field, value) in [
                ("artifact_key", "a".into()),
                ("artifact_key", repo.to_owned()),
                ("artifact_key", format!("format:{repo}")),
                ("artifact_key", format!("{slug}:{repo}-candidate")),
                ("artifact_key", format!("{slug}:{repo} ")),
                ("hf_repo", format!("{repo}-candidate")),
                ("format", "unlisted".into()),
                ("generation", "Zen 8".into()),
                ("visibility", String::new()),
            ] {
                let mut conflict = doc.clone();
                conflict["data"][0]["audit"][field] = json!(value);
                if field == "generation" {
                    conflict["data"][0][field] = json!(value);
                }
                let index: ReleaseIndexOut = serde_json::from_value(conflict).unwrap();
                assert!(index.validate_scope(&ReleaseIndexQuery::default()).is_err());
                assert!(index.data[0].hf_url.is_empty());
            }
        }
    }

    #[test]
    fn public_hub_links_require_exact_repository_and_pin_in_both_views() {
        let repo = "zenlm/zen7-35b-a3b";
        let rev = "eeab14fd78bc2cfdfc75cfa75a5dfb4b583bd165";
        let url = format!("https://huggingface.co/{repo}");
        for (id, link, keep) in [
            (repo, url.clone(), true),
            (repo, format!("{url}/tree/{rev}"), true),
            (repo, format!("{url}/tree/main"), false),
            (repo, format!("{url}/tree/{}", "1".repeat(40)), false),
            (repo, format!("{url}-other"), false),
            (repo, format!("{url}?query"), false),
            (repo, format!("{url}#fragment"), false),
            (repo, "https://example.invalid/".into(), false),
            ("zenlm/..", "https://huggingface.co/zenlm/..".into(), false),
            (
                "zenlm/extra/path",
                "https://huggingface.co/zenlm/extra/path".into(),
                false,
            ),
        ] {
            let mut doc = pending();
            for pointer in ["/data/0/audit", "/by_lineage/0/entries/0/audit"] {
                let audit = doc.pointer_mut(pointer).unwrap();
                audit["hf_repo"] = json!(id);
                audit["hf_revision"] = json!(rev);
                audit["hf_url"] = json!(link);
            }
            let index: ReleaseIndexOut = serde_json::from_value(doc.clone()).unwrap();
            index.validate_scope(&ReleaseIndexQuery::default()).unwrap();
            let projected = serde_json::to_value(index).unwrap();
            assert_eq!(projected["data"], projected["by_lineage"][0]["entries"]);
            assert_eq!(
                projected["data"][0]["audit"].get("hf_url"),
                keep.then_some(&json!(link))
            );
            doc["visibility"] = json!("private_included");
            let authorized: ReleaseIndexOut = serde_json::from_value(doc).unwrap();
            assert_eq!(authorized.data[0].hf_url, link);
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
