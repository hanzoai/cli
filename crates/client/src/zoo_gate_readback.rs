//! Evidence needed by hanzo-packager on the authenticated model detail read.
//! Other resources reuse these model types. Never hydrate their private fields
//! through a catalog list, public response, or unscoped deserialization.
use crate::zoo_catalog_types::ModelDetailOut;
use crate::zoo_open_types::{ZooGateResult, ZooGateSpec, ZooModelFormat};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    #[serde(flatten)]
    pub gate: ZooGateSpec,
    pub version: String,
    pub receipt_key: String,
    pub required: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_digest: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_checkpoint_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokenizer_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_version: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_card_sha256: Option<String>,
}

pub(crate) struct ScopedDetail<const PRIVATE: bool>(pub ModelDetailOut);

impl<'de, const PRIVATE: bool> Deserialize<'de> for ScopedDetail<PRIVATE> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let body = Value::deserialize(deserializer)?;
        let mut output = ModelDetailOut::deserialize(&body)
            .map_err(|_| D::Error::custom("invalid Zoo model detail"))?;
        match output.visibility.as_str() {
            "private_included" if PRIVATE => {
                read_evidence(&body, &mut output)
                    .map_err(|_| D::Error::custom("invalid Zoo gate evidence"))?;
            }
            "public" => {
                // Match the public gate projection even for legacy servers.
                let model = &mut output.model;
                model.blockers.clear();
                model.owner.clear();
                model.eta.clear();
                model.active_job_id.clear();
                model.notes.clear();
                model.updated_at.clear();
                model.publication = None;
                for format in &mut model.formats {
                    let f = std::mem::take(format);
                    *format = ZooModelFormat {
                        format: f.format,
                        label: f.label,
                        role: f.role,
                        required_for_cert: f.required_for_cert,
                        hf_repo: f.hf_repo,
                        gates_passed: f.gates_passed,
                        gates_total: f.gates_total,
                        certified: f.certified,
                        gates: f
                            .gates
                            .into_iter()
                            .map(|gate| ZooGateResult {
                                gate: gate.gate,
                                name: gate.name,
                                description: gate.description,
                                status: gate.status,
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    };
                }
            }
            _ => return Err(D::Error::custom("unexpected Zoo model visibility")),
        }
        Ok(Self(output))
    }
}

// Deserialize both views from exactly the same JSON tree. The typed arrays are
// in wire order, so no join on an alias, label, revision or gate name is needed.
fn read_evidence(body: &Value, output: &mut ModelDetailOut) -> serde_json::Result<()> {
    if let Some(specs) = body.get("gate_specs").filter(|s| !s.is_null()) {
        output.gate_specs = Vec::<Spec>::deserialize(specs)?;
    }
    let model = &body["model"];
    if let Some(summary) = &mut output.model.gates_summary {
        summary.readback = Decision::deserialize(&model["gates_summary"])?;
    }
    for (i, format) in output.model.formats.iter_mut().enumerate() {
        let record = &model["formats"][i];
        format.readback = Format::deserialize(record)?;
        for (j, gate) in format.gates.iter_mut().enumerate() {
            gate.readback = Check::deserialize(&record["gates"][j])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project<const PRIVATE: bool>(source: Value) -> serde_json::Result<Value> {
        let result = serde_json::from_value::<ScopedDetail<PRIVATE>>(source)?;
        serde_json::to_value(result.0)
    }

    #[test]
    fn private_detail_preserves_denials_and_absence_without_inventing_evidence() {
        let result = project::<true>(json!({
            "visibility": "private_included",
            "model": {
                "gates_summary": {"publication_allowed": false},
                "formats": [{"gates": [{"verified":false}, {}]}, {"gates": null}]
            }
        }))
        .unwrap();
        assert!(result.get("gate_specs").is_none());
        let model = &result["model"];
        assert_eq!(model["gates_summary"]["publication_allowed"], false);
        assert!(model["gates_summary"].get("subject_digest").is_none());
        let checks = &model["formats"][0]["gates"];
        assert_eq!(checks[0]["verified"], false);
        assert!(checks[1].get("verified").is_none());
        assert!(model["formats"][1].get("gate_version").is_none());
    }

    #[test]
    fn only_requested_private_detail_can_return_evidence() {
        let mut body = json!({
            "visibility": "private_included",
            "model": {
                "gates_summary": {"subject_digest":"withheld"},
                "formats":[{"checkpoint_sha256":"withheld", "runtime_sha256":"withheld",
                    "gates":[{"report_sha256":"withheld", "receipt_ref":"withheld"}]}]
            }
        });
        assert!(project::<false>(body.clone()).is_err());
        let generic: ModelDetailOut = serde_json::from_value(body.clone()).unwrap();
        assert!(generic
            .model
            .gates_summary
            .unwrap()
            .readback
            .subject_digest
            .is_none());
        assert!(generic.model.formats[0].readback.runtime_sha256.is_none());
        assert!(generic.model.formats[0].gates[0]
            .readback
            .report_sha256
            .is_none());
        body["visibility"] = json!("public");
        let public = project::<false>(body.clone()).unwrap();
        assert!(!public.to_string().contains("withheld"));
        assert_eq!(project::<true>(body).unwrap(), public);
    }

    #[test]
    fn malformed_evidence_or_unknown_visibility_cannot_unlock_private_data() {
        assert!(project::<true>(json!({})).is_err());
        assert!(project::<true>(json!({"visibility":"private_included",
            "model":{"formats":[{"gates":[{"verified":"false"}]}]}}))
        .is_err());
        assert!(
            project::<true>(json!({"visibility":"private_included","gate_specs":[{}]})).is_err()
        );
    }
}
