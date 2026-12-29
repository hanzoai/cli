//! A curve point compares the same ordered questions, tools and grading rules.
//! Replay every baseline verdict before allocating a request to the candidate.
use super::{
    mcnemar_exact_p, normalize_sha256_64, sha256_hex, EngineIdentity, EvalItem, MatchedArmSpec,
    SampleMeasurement, EXCLUSION_MANIFEST,
};
use crate::commands::eval::{grade_item, HarnessItem};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

pub(super) const SCHEMA: &str = "hanzo.curve-evaluation/2";

impl EvalItem {
    pub fn grade(&self, answer: &str) -> Result<bool> {
        let item = HarnessItem {
            id: self.id.clone(),
            prompt: self.prompt.clone(),
            expected_answer: self.expected.clone(),
            grader: self.grader.clone(),
        };
        grade_item(&item, answer).context("curve item has no objective grade")
    }
}

pub(super) struct Panel {
    pub items: Vec<EvalItem>,
    pub prompts: String,
    pub tools: String,
    pub grading: String,
}

impl Panel {
    pub fn parse(raw: &str) -> Result<Self> {
        let mut items = Vec::new();
        let mut ids = HashSet::new();
        for (i, line) in raw
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            let row = i + 1;
            let item: EvalItem =
                serde_json::from_str(line).with_context(|| format!("line {row}"))?;
            ensure!(
                !item.id.trim().is_empty()
                    && item.id == item.id.trim()
                    && ids.insert(item.id.clone()),
                "line {row}: missing, padded or duplicate item ID"
            );
            ensure!(
                !item.prompt.trim().is_empty() && !item.expected.trim().is_empty(),
                "line {row}: missing prompt or reference answer"
            );
            ensure!(
                matches!(item.grader.as_str(), "exact" | "choice_last" | "numeric"),
                "line {row}: unsupported curve grader"
            );
            let canonical = if item.grader == "choice_last" {
                format!("ANSWER: {}", item.expected.trim().to_ascii_uppercase())
            } else {
                item.expected.clone()
            };
            ensure!(
                item.grade(&canonical)?,
                "line {row}: invalid reference for grader"
            );
            items.push(item);
        }
        ensure!(!items.is_empty(), "empty curve panel");
        // Tuple framing distinguishes adjacent strings, absent tools, and reassignment.
        let prompts = items.iter().map(|q| (&q.id, &q.prompt)).collect::<Vec<_>>();
        let tools = items.iter().map(|q| (&q.id, &q.tools)).collect::<Vec<_>>();
        let grading = items
            .iter()
            .map(|q| (&q.id, &q.grader, &q.expected))
            .collect::<Vec<_>>();
        Ok(Self {
            prompts: sha256_hex(&serde_json::to_vec(&(SCHEMA, prompts))?),
            tools: sha256_hex(&serde_json::to_vec(&(SCHEMA, tools))?),
            grading: sha256_hex(&serde_json::to_vec(&(SCHEMA, grading))?),
            items,
        })
    }
}

impl EngineIdentity {
    fn measured(&self) -> Result<&str> {
        ensure!(
            !self.model_id.trim().is_empty() && !self.engine_build.trim().is_empty(),
            "missing served model or engine version"
        );
        normalize_sha256_64(&self.base_model_sha256, "base_model_sha256")?;
        ensure!(
            matches!(
                self.weights_scheme.as_deref(),
                Some("file" | "sharded-manifest")
            ),
            "missing or unsupported weights digest scheme"
        );
        for hash in [&self.config_sha256, &self.chat_template_sha256]
            .into_iter()
            .flatten()
        {
            normalize_sha256_64(hash, "model metadata")?;
        }
        for (name, field) in [
            ("weights_sha256", &self.weights_sha256),
            ("binary_sha256", &self.binary_sha256),
            ("tokenizer_sha256", &self.tokenizer_sha256),
            ("identity_sha256", &self.identity_sha256),
        ] {
            normalize_sha256_64(field.as_deref().unwrap_or_default(), name)?;
        }
        ensure!(
            self.runtime_state.as_ref().is_some_and(Vec::is_empty) && self.adapter_sha256.is_none(),
            "unknown or unmeasured engine state"
        );
        self.identity_sha256
            .as_deref()
            .context("missing served identity")
    }
}

struct Score {
    request: String,
    passed: bool,
    inputs: String,
    sampling: String,
    reasoning_budget: Option<u64>,
    prompt_tokens: u64,
    backend: String,
    attention: String,
}

pub(super) struct Measurement(BTreeMap<String, Score>);

impl Panel {
    /// Require evidence from the actual request. A preflight identity alone
    /// cannot show what ran after a hot reload or a routing decision.
    pub fn measure(
        &self,
        samples: &[SampleMeasurement],
        identity: &EngineIdentity,
        arm: &MatchedArmSpec,
    ) -> Result<Measurement> {
        let served = identity.measured()?;
        ensure!(
            !samples.is_empty() && samples.len() == self.items.len(),
            "panel count mismatch"
        );
        let mut scores = BTreeMap::new();
        let mut requests = HashSet::new();
        for (item, sample) in self.items.iter().zip(samples) {
            ensure!(
                item.id == sample.id,
                "missing, reordered or unexpected item"
            );
            ensure!(
                !sample.request_id.is_empty()
                    && sample.request_id == sample.request_id.trim()
                    && requests.insert(&sample.request_id),
                "missing or duplicate engine request ID"
            );
            let e = sample
                .execution
                .as_ref()
                .context("missing unassisted execution evidence")?;
            let run = &e.run;
            ensure!(
                run.identity_sha256 == served
                    && sample.identity_sha256.as_deref() == Some(served)
                    && e.engine.checkpoint_sha256 == identity.base_model_sha256
                    && identity.binary_sha256.as_ref() == Some(&e.engine.binary_sha256),
                "execution identity mismatch"
            );
            for (name, digest) in [
                ("input IDs", &run.input_ids_sha256),
                ("output IDs", &run.output_ids_sha256),
                ("sampling", &run.sampling_sha256),
            ] {
                normalize_sha256_64(digest, name)?;
            }
            let c = &e.controls;
            ensure!(
                matches!(
                    c.backend.as_str(),
                    "cuda" | "metal" | "rocm" | "vulkan" | "cpu"
                ) && c.attention_mode == "dense"
                    && c.generation_mode == "autoregressive"
                    && c.speculative_rounds == 0
                    && e.draft_tokens == 0
                    && c.passes_requested == 1
                    && c.passes_selected == 1
                    && c.passes_executed == 1
                    && run.runtime_state.is_empty()
                    && run.rounds == 1
                    && !run.unhashed_input,
                "unverified or assisted execution"
            );
            let temperature_matches = match run.temperature {
                Some(t) => t == arm.temperature,
                None => arm.temperature < 1e-7,
            };
            ensure!(
                temperature_matches
                    && run.prompt_tokens > 0
                    && run.output_tokens == sample.tokens
                    && sample.tokens > 0
                    && sample.tokens <= u64::from(arm.max_tokens),
                "invalid measured token count or temperature"
            );
            ensure!(
                sample.wall_ms.is_finite()
                    && sample.wall_ms > 0.0
                    && sample.wall_ms <= arm.timeout_secs as f64 * 1000.0
                    && (0.0..=sample.wall_ms).contains(&sample.first_answer_ms)
                    && sample.throughput_tok_s.is_finite()
                    && sample.throughput_tok_s > 0.0
                    && (sample.throughput_tok_s * (sample.wall_ms / 1000.0) - sample.tokens as f64)
                        .abs()
                        <= sample.tokens as f64 * 1e-9,
                "invalid sample timing"
            );
            ensure!(
                !sample.output.trim().is_empty() && item.grade(&sample.output)? == sample.passed,
                "invalid sample verdict"
            );
            scores.insert(
                item.id.clone(),
                Score {
                    request: sample.request_id.clone(),
                    passed: sample.passed,
                    inputs: run.input_ids_sha256.clone(),
                    sampling: run.sampling_sha256.clone(),
                    reasoning_budget: e.reasoning_budget,
                    prompt_tokens: run.prompt_tokens,
                    backend: c.backend.clone(),
                    attention: c.attention_mode.clone(),
                },
            );
        }
        Ok(Measurement(scores))
    }
}

pub(super) struct Baseline {
    run_id: String,
    checkpoint: &'static str,
    digest: String,
    identity: EngineIdentity,
    scores: BTreeMap<String, Score>,
}

impl Baseline {
    pub fn read(
        raw: &[u8],
        study: &str,
        suite: &str,
        panel: &Panel,
        arm: &MatchedArmSpec,
    ) -> Result<Self> {
        let r: Value = serde_json::from_slice(raw)?;
        ensure!(
            r["schema"] == SCHEMA
                && r["study_id"] == study
                && r["benchmark_id"] == suite
                && r["mode"] == "exploratory"
                && r["execution_evidence_complete"] == true
                && r["qualification_status"] == "unverified_exploratory"
                && r["publishable"] == false
                && r["trainable"] == false
                && r["completion"] == "complete"
                && r["exclusion_manifest"] == EXCLUSION_MANIFEST
                && r["grading_digest"] == panel.grading,
            "baseline protocol, completion or grading mismatch"
        );
        for key in ["state", "status"] {
            if let Some(state) = r.get(key) {
                ensure!(
                    matches!(state.as_str(), Some("completed" | "success" | "complete")),
                    "baseline is not successful"
                );
            }
        }
        ensure!(
            r["error"].is_null()
                && r["failure"].is_null()
                && r.get("retracted").is_none_or(|x| x == false)
                && r.get("canonical").is_none_or(|x| x == true),
            "baseline is failed, retracted or superseded"
        );
        let run_id = r["run_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("missing baseline run ID")?;
        arm.verify_matched(&serde_json::from_value(r["arm_spec"].clone())?)?;
        let identity: EngineIdentity = serde_json::from_value(r["engine_identity"].clone())?;
        let checkpoint = super::find_checkpoint(
            r["candidate_id"]
                .as_str()
                .context("missing baseline checkpoint")?,
        )?;
        checkpoint.verify_model(&identity.model_id)?;
        let samples: Vec<SampleMeasurement> = serde_json::from_value(r["samples"].clone())?;
        let n = panel.items.len();
        ensure!(
            n > 0 && samples.len() == n && r["n"] == n && r["planned"] == n,
            "baseline count does not match the panel"
        );
        let Measurement(scores) = panel.measure(&samples, &identity, arm)?;
        let passed = scores.values().filter(|s| s.passed).count();
        ensure!(
            r["passed"] == passed
                && r["pass_rate"]
                    .as_f64()
                    .is_some_and(|p| (p - passed as f64 / n as f64).abs() <= f64::EPSILON),
            "baseline aggregate mismatch"
        );
        Ok(Self {
            run_id: run_id.to_owned(),
            checkpoint: checkpoint.id,
            digest: sha256_hex(raw),
            identity,
            scores,
        })
    }

    pub fn check_engine(&self, current: &EngineIdentity) -> Result<()> {
        current.measured()?;
        ensure!(
            self.identity.binary_sha256 == current.binary_sha256
                && self.identity.engine_build == current.engine_build
                && self.identity.weights_scheme == current.weights_scheme
                && self.identity.config_sha256 == current.config_sha256
                && self.identity.quantization == current.quantization
                && self.identity.tokenizer_sha256 == current.tokenizer_sha256
                && self.identity.chat_template_sha256 == current.chat_template_sha256,
            "paired arms require matching engine, tokenizer, template and quantization metadata"
        );
        if self.identity.weights_sha256 == current.weights_sha256 {
            super::find_checkpoint(self.checkpoint)?
                .verify_model(&current.model_id)
                .context("identical weights cannot establish a cross-checkpoint comparison")?;
            ensure!(
                self.identity.base_model_sha256 == current.base_model_sha256
                    && self.identity.identity_sha256 == current.identity_sha256,
                "inconsistent identity for repeated weights"
            );
        } else {
            ensure!(
                self.identity.base_model_sha256 != current.base_model_sha256
                    && self.identity.identity_sha256 != current.identity_sha256,
                "different weights share a checkpoint or served identity"
            );
        }
        Ok(())
    }

    pub fn compare(
        mut self,
        Measurement(samples): Measurement,
        current: &EngineIdentity,
    ) -> Result<Value> {
        self.check_engine(current)?;
        ensure!(
            !samples.is_empty() && samples.len() == self.scores.len(),
            "candidate count mismatch"
        );
        let requests: HashSet<_> = self.scores.values().map(|s| s.request.as_str()).collect();
        ensure!(
            samples
                .values()
                .all(|s| !requests.contains(s.request.as_str())),
            "both arms contain a shared request"
        );
        let (mut n10, mut n01) = (0, 0);
        for (id, s) in &samples {
            let old = self
                .scores
                .remove(id)
                .context("unexpected candidate item")?;
            ensure!(
                old.inputs == s.inputs
                    && old.prompt_tokens == s.prompt_tokens
                    && old.sampling == s.sampling
                    && old.reasoning_budget == s.reasoning_budget
                    && old.backend == s.backend
                    && old.attention == s.attention,
                "paired execution mismatch in input IDs, sampler, budget, backend or attention"
            );
            match (old.passed, s.passed) {
                (false, true) => n10 += 1,
                (true, false) => n01 += 1,
                _ => {}
            }
        }
        ensure!(self.scores.is_empty(), "missing candidate items");
        Ok(
            json!({"baseline_run_id":self.run_id, "baseline_sha256":self.digest,
           "baseline_candidate_id":self.checkpoint, "baseline_weights_sha256":self.identity.weights_sha256,
           "same_weights_digest":self.identity.weights_sha256 == current.weights_sha256,
           "n":samples.len(), "n10":n10, "n01":n01, "ties":samples.len()-n10-n01,
           "p_value":mcnemar_exact_p(n10,n01)}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = r#"{"id":"a","prompt":"6*7","expected":"42"}"#;
    const B: &str =
        r#"{"id":"b","prompt":"Choose the first letter","grader":"choice_last","expected":"A"}"#;

    #[test]
    fn reference_and_id_validation_precedes_scoring() -> Result<()> {
        let official = A.replace("\"expected\"", "\"expected_answer\"");
        assert_eq!(Panel::parse(A)?.grading, Panel::parse(&official)?.grading);
        let conflict = official.replacen('{', "{\"expected\":\"different\",", 1);
        assert!(Panel::parse(&conflict).is_err());
        let panel = Panel::parse(&format!("{A}\n{B}"))?;
        assert!(panel.items[0].grade(" 42\n")?);
        assert!(!panel.items[0].grade("142")?);
        assert!(!panel.items[1].grade("A is possible. B is final.")?);
        assert!(!panel.items[1].grade("ANSWER: A\nANSWER: B")?);
        assert!(panel.items[1].grade("ANSWER: B\nANSWER: A")?);
        for bad in [
            String::new(),
            format!("{A}\n{A}"),
            A.replace("\"a\"", "\" a\""),
            A.replace("42", " "),
            A.replace("6*7", " "),
            B.replace("choice_last", "contains_exact"),
            B.replace("choice_last", "none"),
            B.replace("choice_last", "numeric"),
            B.replace("\"A\"", "\"AB\""),
        ] {
            assert!(Panel::parse(&bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn digest_covers_boundaries_grader_order_and_tool_ownership() -> Result<()> {
        let tool = |s: &str| {
            s.replace(
                '}',
                r#","tools":[{"type":"function","function":{"name":"add"}}]}"#,
            )
        };
        let parse = |a: &str, b: &str| Panel::parse(&format!("{a}\n{b}"));
        let p = parse(A, B)?;
        assert_ne!(p.prompts, parse(B, A)?.prompts);
        assert_ne!(
            p.prompts,
            parse(&A.replace("6*7", "6*"), &B.replace("Choose", "7Choose"))?.prompts
        );
        assert_ne!(p.grading, parse(&A.replace("42", "43"), B)?.grading);
        assert_ne!(
            p.grading,
            parse(A, &B.replace("choice_last", "exact"))?.grading
        );
        assert_ne!(parse(&tool(A), B)?.tools, parse(A, &tool(B))?.tools);
        Ok(())
    }

    #[test]
    fn comparison_uses_every_item_once_and_never_imputes_a_tie() -> Result<()> {
        let digest = |v: &str| sha256_hex(v.as_bytes());
        let engine: EngineIdentity = serde_json::from_value(json!({
            "model_id": "zen7_current", "engine_version": env!("CARGO_PKG_VERSION"),
            "base_model_sha256": digest(A), "weights_sha256": digest(B), "weights_scheme":"file",
            "binary_sha256": digest(env!("CARGO_PKG_VERSION")), "runtime_state": [],
            "identity_sha256": digest(concat!(file!(),":engine")),
            "tokenizer_sha256": digest("tokenizer")
        }))?;
        let panel = Panel::parse(&format!("{A}\n{B}"))?;
        let spec = MatchedArmSpec {
            prompt_digest: panel.prompts.clone(),
            max_tokens: 8,
            temperature: 0.0,
            top_p: 1.0,
            seed: 7,
            tools_digest: panel.tools.clone(),
            timeout_secs: 10,
        };
        let sample = |item: &EvalItem, text: &str| {
            json!({"id":item.id,"passed":item.grade(text).unwrap(),"output":text,
            "identity_sha256":engine.identity_sha256,"request_id":digest(&item.id),
            "first_answer_ms":1.0,"wall_ms":2.0,"throughput_tok_s":500.0,"tokens":1,
            "execution":{
                "engine":{"checkpoint_sha256":engine.base_model_sha256,"binary_sha256":engine.binary_sha256},
                "draft_tokens":0,
                "controls":{"generation_mode":"autoregressive","attention_mode":"dense",
                    "speculative_rounds":0,"backend":"cpu","passes_requested":1,
                    "passes_selected":1,"passes_executed":1},
                "run":{"identity_sha256":engine.identity_sha256,"input_ids_sha256":digest(&item.prompt),
                    "output_ids_sha256":digest(text),"sampling_sha256":sha256_hex(&serde_json::to_vec(&spec).unwrap()),
                    "rounds":1,"unhashed_input":false,"temperature":null,"prompt_tokens":2,"output_tokens":1}
            }})
        };
        let samples = [
            sample(&panel.items[0], "142"),
            sample(&panel.items[1], "ANSWER: A"),
        ];
        let raw = json!({"schema":SCHEMA, "run_id":"r", "candidate_id":"zen7_current", "mode":"exploratory","study_id":"study","execution_evidence_complete":true,
          "qualification_status":"unverified_exploratory","publishable":false,
            "benchmark_id":"suite","exclusion_manifest":EXCLUSION_MANIFEST,"trainable":false,
            "completion":"complete","planned":2,"n":2,"passed":1,"pass_rate":0.5,"engine_identity":engine,
            "grading_digest":panel.grading,"arm_spec":spec,"samples":samples});
        let read =
            |v: &Value| Baseline::read(&serde_json::to_vec(v)?, "study", "suite", &panel, &spec);
        let compare = |v: Value| -> Result<Value> {
            let xs: Vec<SampleMeasurement> = serde_json::from_value(v)?;
            read(&raw)?.compare(panel.measure(&xs, &engine, &spec)?, &engine)
        };
        let mut replay = json!([
            sample(&panel.items[0], "42"),
            sample(&panel.items[1], "ANSWER: B")
        ]);
        assert!(compare(replay.clone()).is_err());
        for (i, s) in replay.as_array_mut().unwrap().iter_mut().enumerate() {
            s["request_id"] = json!(digest(&format!("repeat-{i}")));
        }
        let tally = compare(replay.clone())?;
        assert_eq!(tally["same_weights_digest"], true);
        let mut wrong = engine.clone();
        wrong.model_id = "zen7_10k".into();
        assert!(read(&raw)?.check_engine(&wrong).is_err());
        wrong.weights_sha256 = Some(digest("another checkpoint"));
        assert!(read(&raw)?.check_engine(&wrong).is_err());
        assert_eq!(
            (
                tally["n10"].as_u64(),
                tally["n01"].as_u64(),
                tally["ties"].as_u64()
            ),
            (Some(1), Some(1), Some(0))
        );
        for bad in [
            json!([]),
            json!([samples[0]]),
            json!([samples[0], samples[0]]),
            json!([samples[1], samples[0]]),
            json!([samples[1], samples[0], samples[1]]),
        ] {
            assert!(compare(bad.clone()).is_err());
            let mut edited = raw.clone();
            edited["samples"] = bad;
            assert!(read(&edited).is_err());
        }
        for (pointer, change) in [
            ("/study_id", json!("other")),
            ("/candidate_id", json!("zen7_10k")),
            ("/engine_identity/model_id", json!("zen7_10k")),
            ("/samples/0/wall_ms", json!(10001.0)),
            ("/samples/0/throughput_tok_s", json!(5000.0)),
            ("/mode", json!("confirmatory")),
            ("/publishable", json!(true)),
            ("/execution_evidence_complete", json!(false)),
            ("/completion", json!("partial")),
            ("/passed", json!(2)),
            ("/pass_rate", json!(1)),
            ("/n", json!(1)),
            ("/planned", json!(3)),
            ("/grading_digest", json!(digest("other"))),
            ("/arm_spec/max_tokens", json!(16)),
            ("/samples/0/passed", json!(true)),
            ("/samples/0/id", json!("surprise")),
            ("/samples/0/execution", Value::Null),
            ("/samples/0/execution/run/output_tokens", json!(0)),
            ("/samples/0/execution/run/unhashed_input", json!(true)),
            (
                "/samples/0/execution/run/identity_sha256",
                json!(digest("other")),
            ),
            ("/samples/0/execution/controls/speculative_rounds", json!(1)),
            (
                "/samples/0/execution/engine/binary_sha256",
                json!(digest("other")),
            ),
            ("/samples/0/request_id", samples[1]["request_id"].clone()),
        ] {
            let mut edited = raw.clone();
            *edited.pointer_mut(pointer).unwrap() = change;
            assert!(read(&edited).is_err(), "accepted mutation at {pointer}");
        }
        let mut different = replay.clone();
        different[0]["execution"]["reasoning_budget"] = json!(0);
        assert!(compare(different).is_err());
        let mut unknown = replay.clone();
        unknown[0]["execution"]["controls"]["backend"] = json!("unknown");
        assert!(compare(unknown).is_err());
        for field in ["input_ids_sha256", "sampling_sha256"] {
            let mut other = replay.clone();
            other[0]["execution"]["run"][field] = json!(digest("different"));
            assert!(compare(other).is_err());
        }
        for (key, v) in [
            ("status", json!("failed")),
            ("retracted", json!(true)),
            ("error", json!("failure")),
        ] {
            let mut failed = raw.clone();
            failed[key] = v;
            assert!(read(&failed).is_err());
        }
        Ok(())
    }
}
