//! Bounded declarations for investigator labels in the managed queue and
//! Science Ledger. Worker identity and the serving model require separate evidence.
use super::GpuQueueDispatchOptions;
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Scientist {
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub client: Option<String>,
}

/// An exact Tasks attempt. Never inferred from a Science or dispatch receipt.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    namespace: String,
    workflow_id: String,
    execution_id: String,
    attempt: i32,
}

impl std::str::FromStr for Assignment {
    type Err = &'static str;
    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        const INVALID: &str = "expected an exact Tasks reference with namespace (gpu or gpu-jobs), workflow_id, execution_id and a positive 32-bit attempt";
        if !raw.trim_start().starts_with('{') {
            return Err(INVALID);
        }
        let reference: Self = serde_json::from_str(raw).map_err(|_| INVALID)?;
        if !matches!(reference.namespace.as_str(), "gpu" | "gpu-jobs")
            || reference.attempt < 1
            || [&reference.workflow_id, &reference.execution_id]
                .iter()
                .any(|s| label(s, "assignment").as_ref() != Some(*s))
        {
            return Err(INVALID);
        }
        Ok(reference)
    }
}

impl Assignment {
    pub(super) fn request(&self, scientist: &Scientist, run: &Value) -> Result<Value> {
        let mut body = scientist.registration(run)?;
        let row = &mut body["runs"][0];
        if ["id", "study", "benchmark", "system"]
            .iter()
            .any(|name| !row[*name].as_str().is_some_and(|s| !s.trim().is_empty()))
            || run["retry"] == true
        {
            bail!("Assignment registration requires --id, --study, --benchmark and a registered --model. Retry and dispatch are unsupported");
        }
        row["assignment"] = json!(self);
        Ok(body)
    }

    /// A legacy server can register the run while ignoring its Tasks reference.
    /// Even a confirmed reference is not proof of execution or a benchmark score.
    pub(super) fn check_receipt(receipt: &Value) -> Result<()> {
        let data = receipt
            .get("data")
            .filter(|v| v.is_object())
            .unwrap_or(receipt);
        if data["project"] != "default" || data["assignment_count"].as_u64() != Some(1) {
            bail!("Research returned a receipt without confirming exactly one assignment in the default project. Verify the existing run before retrying");
        }
        Ok(())
    }
}

fn identifier(s: &str, assignment: bool) -> bool {
    !s.is_empty()
        && s.len() <= if assignment { 128 } else { 96 }
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c) || assignment && c == b':')
        && safe_identifier(s)
}

fn safe_identifier(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    !s.contains("..")
        && s.parse::<std::net::Ipv4Addr>().is_err()
        && ![".local", ".zt", ".internal", ".lan", ".svc", ".localhost"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        && ![
            "bearer",
            "eyj",
            "sk-",
            "sk_",
            "hk-",
            "hf_",
            "ghp_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "github_pat_",
            "xoxb-",
            "xoxa-",
            "xoxp-",
            "xoxr-",
            "xoxs-",
            "akia",
            "asia",
            "access_token",
            "access-token",
            "secret-",
            "secret_",
            "password-",
            "password_",
            "token-",
            "token_",
        ]
        .iter()
        .any(|prefix| {
            lower.starts_with(prefix)
                || lower
                    .match_indices(|c| matches!(c, '.' | '_' | '-' | ':'))
                    .any(|(i, _)| lower[i + 1..].starts_with(prefix))
        })
}

pub(super) fn label(raw: &str, kind: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() > 128
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "" | "unknown"
                | "none"
                | "unspecified"
                | "undefined"
                | "null"
                | "unattributed"
                | "localhost"
                | "n/a"
        )
    {
        return None;
    }
    let is_id = |v: &str| identifier(v, kind == "assignment");
    let valid = match kind {
        "zoo_agent" => {
            crate::commands::science_fleet::validate_id(s).is_ok()
                && safe_identifier(s)
                && s.split(':').all(safe_identifier)
        }
        "model" if s.contains('/') => s
            .split_once('/')
            .is_some_and(|(org, model)| !org.contains('.') && is_id(org) && is_id(model)),
        "client" if s.contains('@') => s.split_once('@').is_some_and(|(client, ver)| {
            let (number, suffix) = ver
                .split_once('-')
                .map_or((ver, None), |(n, s)| (n, Some(s)));
            is_id(client)
                && (2..=4).contains(&number.split('.').count())
                && number
                    .split('.')
                    .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                && suffix.is_none_or(is_id)
        }),
        _ => is_id(s),
    };
    valid.then(|| s.to_owned())
}

/// Use only the declaration supplied by the user's CLI or agent environment.
/// Do not derive an investigator from the user, hostname or command text.
fn resolve(
    explicit: Option<&str>,
    keys: &[&str],
    kind: &str,
    flag: &str,
) -> Result<Option<String>> {
    if let Some(value) = explicit.filter(|v| !v.trim().is_empty()) {
        return label(value, kind).map(Some).ok_or_else(|| {
            anyhow::anyhow!("invalid {flag} declaration. Supply a short public label")
        });
    }
    Ok(keys
        .iter()
        .find_map(|key| std::env::var(key).ok().and_then(|v| label(&v, kind))))
}

pub(super) fn group(raw: Option<&str>) -> Result<Option<String>> {
    resolve(raw, &["HANZO_EXPERIMENT_GROUP"], "id", "--experiment-group")
}

pub(super) fn subject(model: Option<&str>) -> Option<String> {
    // A --model argument can also be a local checkpoint path. A path is
    // neither a model identifier nor safe to copy to attribution metadata.
    model.and_then(|v| label(v, "model"))
}

impl Scientist {
    pub fn resolve(
        id: Option<&str>,
        model: Option<&str>,
        harness: Option<&str>,
        client: Option<&str>,
    ) -> Result<Self> {
        Ok(Self {
            agent_id: resolve(id, &["HANZO_AGENT_ID"], "id", "--agent-id")?,
            model: resolve(
                model,
                &["HANZO_AGENT_MODEL", "AGENT_MODEL"],
                "model",
                "--agent-model",
            )?,
            harness: resolve(
                harness,
                &["HANZO_AGENT_HARNESS", "AGENT_HARNESS"],
                "id",
                "--agent-harness",
            )?,
            client: resolve(client, &["HANZO_MCP_CLIENT"], "client", "--mcp-client")?.or_else(
                || {
                    label(
                        &format!("hanzo-cli@{}", env!("CARGO_PKG_VERSION")),
                        "client",
                    )
                },
            ),
        })
    }

    pub fn for_queue(opts: &GpuQueueDispatchOptions) -> Result<Self> {
        Self::resolve(
            opts.agent_id.as_deref(),
            opts.agent_model.as_deref(),
            opts.agent_harness.as_deref(),
            opts.mcp_client.as_deref(),
        )
    }

    fn declaration(&self) -> Value {
        let mut who = json!({"schema":"scientist/v1","source":"declared"});
        for (key, value) in [
            ("agent_id", &self.agent_id),
            ("model", &self.model),
            ("harness", &self.harness),
            ("mcp_client", &self.client),
        ] {
            if let Some(value) = value {
                who[key] = json!(value);
            }
        }
        who
    }

    pub fn annotate(&self, input: &mut Map<String, Value>, target: Option<&str>) {
        for (key, value) in [
            ("agent_id", &self.agent_id),
            ("agent_model", &self.model),
            ("agent_harness", &self.harness),
            ("mcp_client", &self.client),
        ] {
            if let Some(value) = value {
                input.insert(key.into(), json!(value));
            }
        }
        if let Some(model) = subject(target) {
            input.insert("target_model".into(), json!(model));
        }
        input.insert("scientist".into(), self.declaration());
    }

    /// A Research registration is unscored. IAM owns "by", Eval owns all
    /// numbers, and an experiment target is a system, not a measured reader.
    pub fn registration(&self, run: &Value) -> Result<Value> {
        if ["expected_questions", "answered"]
            .iter()
            .any(|k| run.get(*k).is_some_and(|n| n.as_i64() != Some(0)))
            || run["dispatch"] == true
        {
            bail!("Research only registers unscored runs. Use the evaluation service for measurements");
        }
        let mut row = Map::new();
        for (src, dst) in [
            ("run_id", "id"),
            ("study_id", "study"),
            ("benchmark_id", "benchmark"),
            ("split", "split"),
            ("candidate_id", "candidate"),
            ("experiment_group", "experiment_group"),
        ] {
            if let Some(value) = run[src].as_str().filter(|s| !s.trim().is_empty()) {
                row.insert(dst.into(), json!(value));
            }
        }
        if let Some(model) = subject(run["target_model"].as_str()) {
            row.insert("system".into(), json!(model));
        }
        for (key, value) in [
            ("agent_model", &self.model),
            ("agent_harness", &self.harness),
            ("mcp_client", &self.client),
        ] {
            if let Some(value) = value {
                row.insert(key.into(), json!(value));
            }
        }
        let mode = run["mode"].as_str().unwrap_or_default();
        let notes = run["notes"].as_str().unwrap_or_default();
        row.insert("notes".into(), json!(format!("mode={mode} | {notes}")));
        Ok(json!({"runs":[row]}))
    }
}

pub(super) fn check_subject(existing: &Value, target: Option<&str>) -> Result<()> {
    if let Some(requested) = subject(target) {
        for key in ["target_model", "model", "model_id"] {
            if existing
                .get("input")
                .and_then(|v| v.get(key))
                .is_some_and(|v| v != &requested)
            {
                bail!("existing activity names a different model. Reconcile its job and run IDs before retrying");
            }
        }
    }
    Ok(())
}

/// A Research run can be disambiguated from another investigator's run
/// with the same requested ID. Remember the canonical ledger identity.
pub(super) fn resolved_run<'a>(response: &'a Value, requested: &'a str) -> Result<&'a str> {
    let receipt = response
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(response);
    let listed = receipt
        .get("resolved_ids")
        .map(|v| {
            v.as_object()
                .ok_or_else(|| anyhow::anyhow!("invalid resolved Science run IDs"))
        })
        .transpose()?
        .and_then(|v| v.get(requested));
    let direct = receipt.get("run_id");
    if direct.is_some() && listed.is_some() && direct != listed {
        bail!("conflicting Science receipt IDs. Inspect the returned receipt");
    }
    let id = match listed.or(direct) {
        Some(v) => v.as_str().unwrap_or_default(),
        None if receipt["recorded"].as_u64().is_some_and(|n| n <= 1)
            && receipt["canonical"].as_u64().is_some_and(|n| n > 0)
            && receipt
                .get("resolved_ids")
                .is_none_or(|v| v.as_object().is_some_and(Map::is_empty)) =>
        {
            requested
        }
        None => bail!("missing Science run receipt. Check the ledger before retrying"),
    };
    if id.trim().is_empty() || id.chars().any(char::is_control) {
        bail!("missing Science run identity. Inspect the returned receipt");
    }
    Ok(id)
}

/// The Science execute operation only accepts an Eval, Benchmark or
/// Experiment reference. An unscored Research registration is a design
/// record. A duplicate registration must not append another operation.
pub(super) fn registration_pointer(run: &Value, receipt: &Value) -> Result<Option<Value>> {
    let row = receipt
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(receipt);
    match row["recorded"].as_u64() {
        Some(0) => return Ok(None),
        Some(1) if row["canonical"].as_u64().is_some_and(|v| v > 0) => {}
        _ => bail!("no single Research registration receipt"),
    }
    if run["dispatch"] != false || run["expected_questions"] != 0 || run["answered"] != 0 {
        bail!("only an unscored registration can link to a planned operation");
    }
    let id = resolved_run(receipt, run["run_id"].as_str().unwrap_or_default())?;
    if id.is_empty()
        || id.len() > 128
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
    {
        bail!("invalid Science run reference");
    }
    let mut reference = json!({"runId": id});
    for (key, dest) in [
        ("study_id", "studyId"),
        ("benchmark_id", "benchmarkId"),
        ("candidate_id", "candidateId"),
        ("agent_model", "agentModel"),
        ("agent_harness", "agentHarness"),
        ("mcp_client", "mcpClient"),
        ("experiment_group", "experimentGroup"),
    ] {
        if let Some(v) = run[key].as_str().filter(|s| !s.trim().is_empty()) {
            reference[dest] = json!(v.trim());
        }
    }
    Ok(Some(json!({
        "kind": "design", "status":"planned", "surface":"/v1/research",
        "upstreamRef": format!("/v1/research/runs?id={id}"), "runRef":reference,
        "metadata":{"attribution":"declared"}
    })))
}

pub(super) fn verifies_pointer(record: &Value, sent: &Value) -> bool {
    let row = record
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(record);
    row["id"].as_str().is_some_and(|id| !id.trim().is_empty())
        && ["kind", "status", "surface", "upstreamRef", "runRef"]
            .iter()
            .all(|k| row[*k] == sent[*k])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assignment_requires_an_exact_tasks_reference() {
        let item = json!({"namespace":"gpu-jobs","workflow_id":"job:segment.a","execution_id":"run_b","attempt":1});
        let parse = |v: &Value| v.to_string().parse::<Assignment>();
        let reference = parse(&item).unwrap();
        assert_eq!(json!(reference), item);
        for name in ["namespace", "workflow_id", "execution_id", "attempt"] {
            let mut partial = item.clone();
            partial.as_object_mut().unwrap().remove(name);
            assert!(parse(&partial).is_err());
        }
        for (key, value) in [
            ("namespace", json!("other")),
            ("workflow_id", json!("unknown")),
            ("execution_id", json!(" leading-space")),
            ("execution_id", json!("secret-value")),
            ("workflow_id", json!("x".repeat(129))),
            ("job_id", json!("alias")),
            ("worker", json!("declared")),
            ("attempt", json!(0)),
            ("attempt", json!(2_147_483_648_u64)),
            ("attempt", json!(-1)),
            ("attempt", json!("1")),
            ("attempt", json!(1.1)),
        ] {
            let mut other = item.clone();
            other[key] = value;
            assert!(parse(&other).is_err(), "{key}");
        }
        let duplicate = item.to_string().replacen('{', r#"{"attempt":1,"#, 1);
        assert!(duplicate.parse::<Assignment>().is_err());
        assert!(json!(["gpu", "job", "run", 2])
            .to_string()
            .parse::<Assignment>()
            .is_err());
        let mut end = item;
        end["namespace"] = json!("gpu");
        end["attempt"] = json!(i32::MAX);
        end["workflow_id"] = json!("a".repeat(128));
        assert!(parse(&end).is_ok());
    }

    #[test]
    fn assignment_is_opt_in_unscored_and_acknowledged_separately() {
        use super::super::RunCreateArgs;
        use clap::{Args, FromArgMatches};
        let cmd = RunCreateArgs::augment_args(clap::Command::new("run"));
        cmd.clone().debug_assert();
        let item =
            json!({"namespace":"gpu","workflow_id":"job","execution_id":"execution","attempt":3});
        let text = item.to_string();
        let argv = [
            "run",
            "--id",
            "experiment",
            "--study",
            "study",
            "--benchmark",
            "benchmark",
            "--model",
            "series/target",
            "--assignment",
            &text,
        ];
        let parse = |args: &[&str]| {
            cmd.clone()
                .try_get_matches_from(args.iter().copied())
                .and_then(|m| RunCreateArgs::from_arg_matches(&m))
        };
        let args = parse(&argv).unwrap();
        let assignment = args.assignment.unwrap();
        assert_eq!(json!(assignment), item);
        assert!(parse(&argv[..9]).unwrap().assignment.is_none());
        for extra in [
            vec!["--dispatch"],
            vec!["--retry"],
            vec!["--agent-id", "person"],
            vec!["--on", "local"],
            vec!["--command", "unused"],
        ] {
            assert!(parse(&[argv.to_vec(), extra].concat()).is_err());
        }
        for index in [1, 3, 5, 7] {
            let mut partial = argv.to_vec();
            partial.drain(index..index + 2);
            assert!(parse(&partial).is_err());
        }
        let scientist = Scientist {
            model: Some("controller".into()),
            ..Default::default()
        };
        let run = json!({"run_id":args.id,"study_id":args.study,"benchmark_id":args.benchmark,"target_model":args.exec.model});
        assert!(scientist.registration(&run).unwrap()["runs"][0]
            .get("assignment")
            .is_none());
        let body = assignment.request(&scientist, &run).unwrap();
        let row = &body["runs"][0];
        assert_eq!(row["id"], "experiment");
        assert_eq!(row["system"], "series/target");
        assert_eq!(row["agent_model"], "controller");
        assert_eq!(row["assignment"], item);
        assert!(row.get("by").is_none());
        for (key, value) in [
            ("target_model", json!("")),
            ("retry", json!(true)),
            ("answered", json!(1)),
            ("dispatch", json!(true)),
        ] {
            let mut rejected = run.clone();
            rejected[key] = value;
            assert!(assignment.request(&scientist, &rejected).is_err());
        }
        assert!(Assignment::check_receipt(
            &json!({"data":{"project":"default","assignment_count":1}})
        )
        .is_ok());
        assert!(
            Assignment::check_receipt(&json!({"project":"other","assignment_count":1})).is_err()
        );
        assert!(Assignment::check_receipt(&json!({"project":"default"})).is_err());
        for count in [Value::Null, json!(0), json!(2), json!("1")] {
            assert!(Assignment::check_receipt(
                &json!({"project":"default","assignment_count":count})
            )
            .is_err());
        }
    }

    #[test]
    fn authoritative_run_disambiguation() {
        assert_eq!(
            resolved_run(
                &json!({"resolved_ids":{"requested":"canonical"}}),
                "requested"
            )
            .unwrap(),
            "canonical"
        );
        assert_eq!(
            resolved_run(&json!({"data":{"run_id":"canonical"}}), "requested").unwrap(),
            "canonical"
        );
        assert_eq!(
            resolved_run(&json!({"recorded":0,"canonical":2}), "requested").unwrap(),
            "requested"
        );
        assert!(resolved_run(
            &json!({"resolved_ids":{"requested":"canonical"},"run_id":"different"}),
            "requested"
        )
        .is_err());
        assert!(resolved_run(&json!({"resolved_ids":{"requested":null}}), "requested").is_err());
        for malformed in [
            Value::Null,
            json!({}),
            json!({"recorded":1,"canonical":0}),
            json!({"recorded":2,"canonical":3}),
            json!({"recorded":1,"canonical":2,"resolved_ids":{"other":"run"}}),
        ] {
            assert!(resolved_run(&malformed, "requested").is_err());
        }
    }

    #[test]
    fn operation_links_only_new_registrations_and_preserves_canonical_identity() {
        let mut run = json!({"run_id":"registration","dispatch":false,"answered":0,
            "expected_questions":0,"study_id":"study","benchmark_id":"benchmark",
            "agent_model":"org/investigator","target_model":"org/subject",
            "experiment_group":"compare"});
        let mut record = json!({"recorded":1,"canonical":2,
            "resolved_ids":{"registration":"registration-resolved"}});
        let pointer = registration_pointer(&run, &record).unwrap().unwrap();
        assert_eq!(pointer["kind"], "design");
        assert_eq!(pointer["status"], "planned");
        assert_eq!(pointer["runRef"]["agentModel"], "org/investigator");
        assert_eq!(pointer["runRef"]["experimentGroup"], "compare");
        assert_eq!(pointer["runRef"]["runId"], "registration-resolved");
        assert_eq!(
            pointer["upstreamRef"],
            "/v1/research/runs?id=registration-resolved"
        );
        assert!(pointer["runRef"].get("machine").is_none());
        assert!(!verifies_pointer(&pointer, &pointer));
        let mut stamped = pointer.clone();
        stamped["id"] = json!("operation");
        assert!(verifies_pointer(&stamped, &pointer));
        stamped["runRef"]["agentModel"] = json!("org/subject");
        assert!(!verifies_pointer(&stamped, &pointer));
        run["dispatch"] = json!(true);
        assert!(registration_pointer(&run, &record).is_err());
        run["dispatch"] = json!(false);
        record["recorded"] = json!(0);
        assert!(registration_pointer(&run, &record).unwrap().is_none());
        assert!(registration_pointer(&run, &Value::Null).is_err());
        assert!(group(Some("unbounded /group")).is_err());
    }

    #[test]
    fn workload_and_investigator_are_separate() {
        let who = Scientist::resolve(
            Some("review-agent"),
            Some("org/author"),
            Some("cli"),
            Some("hanzo-cli@1.2.3"),
        )
        .unwrap();
        let mut input = Map::new();
        who.annotate(&mut input, Some("org/subject"));
        assert_eq!(input["target_model"], "org/subject");
        assert_eq!(input["agent_model"], "org/author");
        assert_eq!(input["scientist"]["model"], "org/author");
        assert_eq!(input["scientist"]["source"], "declared");
        assert_eq!(input["scientist"]["harness"], "cli");
        assert_eq!(input["scientist"]["agent_id"], "review-agent");
        for key in [
            "model",
            "worker",
            "autonomous",
            "observed",
            "agent_session_id",
        ] {
            assert!(!input.contains_key(key));
        }
        let mut pending = Value::Object(input.clone());
        pending["run_id"] = json!("experiment");
        pending["study_id"] = json!("study");
        pending["benchmark_id"] = json!("bench");
        pending["expected_questions"] = json!(0);
        pending["answered"] = json!(0);
        let ledger = who.registration(&pending).unwrap();
        let row = &ledger["runs"][0];
        assert_eq!(row["system"], input["target_model"]);
        assert_eq!(row["agent_model"], input["agent_model"]);
        for field in [
            "questions",
            "answered",
            "completion",
            "by",
            "agent_id",
            "reader",
            "scientist",
            "measures",
            "command",
        ] {
            assert!(row.get(field).is_none());
        }
        pending["answered"] = json!(1);
        assert!(who.registration(&pending).is_err());
        pending["answered"] = json!(0);
        pending["dispatch"] = json!(true);
        assert!(who.registration(&pending).is_err());
    }

    #[test]
    fn declarations_exclude_paths_unknowns_and_control_values() {
        let mut input = Map::new();
        Scientist::default().annotate(&mut input, None);
        assert_eq!(input.len(), 1);
        for bad in [
            "",
            "unknown",
            "org/sub/model",
            "dir/../path",
            "reserved.internal",
            "person@example.net",
            "https://example.invalid",
            "1.2.3.4",
            "a\nb",
        ] {
            assert!(subject(Some(bad)).is_none());
        }
        let row = json!({"input":{"target_model":"subject"}});
        check_subject(&row, Some("subject")).unwrap();
        assert!(check_subject(&row, Some("investigator")).is_err());
    }
}
