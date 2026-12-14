//! `hanzo eval <model>` — independent model verification from one Engine receipt.
//!
//! The CLI measures, grades, hashes and estimates nothing. It asks the local engine
//! (`POST /v1/models/verify`, loopback only, zero credentials), validates the single
//! `hanzo.verification-receipt/1` it returns, and reports what that receipt proves.
//!
//! Invariants:
//! - Offline verification needs no account and sends no cloud auth.
//! - Auth is required only for `--submit`; submissions are private by default.
//! - Every transmitted scope (publish, raw samples, training) is re-read from the
//!   stored consent record at the moment of transmission.
//! - A receipt missing any qualifying evidence is shown as unverifiable and can only
//!   be submitted as a private, unqualified run.

mod consent;
mod endpoint;
mod receipt;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use colored::*;
use serde::Serialize;
use serde_json::{json, Value};

use crate::commands::network;
use crate::config::Config;
use crate::iam::{paths, store};
use consent::{Scope, Store};
use receipt::{Receipt, NOT_MEASURED};

const DEFAULT_ENGINE_URL: &str = "http://127.0.0.1:36900";

#[derive(Debug, Clone, Args)]
pub struct EvalArgs {
    /// Model ID or alias to verify locally (e.g. `zen7`, `zen7-mini`, `zen7-coder`, `zen7-cyber`)
    #[arg(value_name = "MODEL")]
    pub model: String,

    /// Submit the receipt to `/v1/research/runs` & `/v1/research/experiments` (private)
    #[arg(long)]
    pub submit: bool,

    /// Also publish via `POST /v1/research/grants` (requires `--submit` and the `publish` consent scope)
    #[arg(long, requires = "submit")]
    pub public: bool,

    /// Also send raw sample outputs (requires `--submit` and the `share-raw` consent scope)
    #[arg(long = "share-raw", requires = "submit")]
    pub share_raw: bool,

    /// Local engine URL: a literal loopback IP (defaults to `HANZO_ENGINE_URL` or `http://127.0.0.1:36900`)
    #[arg(long = "engine-url", value_name = "URL")]
    pub engine_url: Option<String>,

    /// Cap generated tokens per item (the engine's suite default when omitted)
    #[arg(long = "max-tokens", value_name = "N")]
    pub max_tokens: Option<u64>,

    /// Record consent for a scope in the local consent record, then continue
    #[arg(long = "grant-consent", value_enum, value_name = "SCOPE")]
    pub grant_consent: Vec<Scope>,

    /// Withdraw consent for a scope in the local consent record, then continue
    #[arg(long = "revoke-consent", value_enum, value_name = "SCOPE")]
    pub revoke_consent: Vec<Scope>,

    /// Emit structured JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmissionReceipt {
    pub run_id: String,
    pub runs_status: u16,
    pub experiments_status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_status: Option<u16>,
    pub visibility: String,
    pub qualified: bool,
    pub shared_raw_samples: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalReport {
    pub receipt: Receipt,
    pub qualified: bool,
    pub missing_evidence: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission: Option<SubmissionReceipt>,
}

/// Resolve authentication token ONLY for `--submit`.
/// Priority: explicit `$HANZO_API_KEY` env var -> active `hanzo auth` token in keyring.
pub async fn resolve_submit_token(cfg: &mut Config, env_api_key: Option<&str>) -> Result<String> {
    if let Some(key) = env_api_key.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(key.to_string());
    }
    if let Ok(Some((_, tok))) = store::active_token(cfg, paths::DEFAULT_BRAND).await {
        if !tok.access_token.trim().is_empty() && !store::spent(&tok.access_token) {
            return Ok(tok.access_token);
        }
    }
    bail!(
        "`--submit` requires authentication: set `HANZO_API_KEY` or run `hanzo auth login`.\n\
         Tip: omit `--submit` to run verification completely offline with zero account or API key."
    )
}

/// Ask for a scope that the stored record must grant right now; refuse otherwise.
fn require(consent: &Store, scope: Scope, flag: &str) -> Result<()> {
    ensure!(
        consent.allows(scope)?,
        "`{flag}` needs the {scope:?} consent scope; grant it with `--grant-consent {}`",
        scope
            .to_possible_value()
            .map(|v| v.get_name().to_string())
            .unwrap_or_default()
    );
    Ok(())
}

/// Verify `args.model` against the engine at `engine_url`; submit when asked.
pub async fn execute_eval(
    args: &EvalArgs,
    engine_url: &str,
    api_base: Option<&str>,
    submit_token: Option<&str>,
    consent: &Store,
) -> Result<EvalReport> {
    let model = args.model.trim();
    ensure!(!model.is_empty(), "model name cannot be empty");
    if args.submit && submit_token.map(str::trim).unwrap_or("").is_empty() {
        bail!("`--submit` requires authentication (`HANZO_API_KEY` or `hanzo auth login`)");
    }
    if args.share_raw {
        require(consent, Scope::ShareRaw, "--share-raw")?;
    }
    if args.public {
        require(consent, Scope::Publish, "--public")?;
    }

    let bytes = endpoint::verify(engine_url, model, args.max_tokens, args.share_raw).await?;
    let receipt = Receipt::parse(&bytes, args.share_raw)?;
    let missing_evidence = receipt.missing_evidence();
    let mut report = EvalReport {
        qualified: missing_evidence.is_empty(),
        missing_evidence,
        receipt,
        submission: None,
    };

    ensure!(
        !args.public || report.qualified,
        "refusing to publish an unqualified run (missing: {}); drop `--public` to submit it privately",
        report.missing_evidence.join(", ")
    );
    if args.submit {
        let base = api_base
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("no Hanzo API origin configured for `--submit`"))?;
        let token = submit_token.map(str::trim).unwrap_or_default();
        report.submission = Some(submit(args, base, token, &report, consent).await?);
    }
    Ok(report)
}

async fn post(client: &reqwest::Client, url: String, token: &str, body: &Value) -> Result<u16> {
    let resp = client
        .post(&url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .with_context(|| format!("POST {url} failed"))?;
    let status = resp.status();
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        bail!("POST {url} returned HTTP {status}: {detail}");
    }
    Ok(status.as_u16())
}

/// Submit privately; raw samples and publication are each re-checked against the
/// stored consent record immediately before the request that carries them.
async fn submit(
    args: &EvalArgs,
    api_base: &str,
    token: &str,
    report: &EvalReport,
    consent: &Store,
) -> Result<SubmissionReceipt> {
    let r = &report.receipt;
    let run_id = r.receipt_sha256.clone();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("failed to initialize cloud HTTP client")?;

    let (right, graded) = r.correctness();
    let mut measures = Vec::new();
    if graded == r.items.len() {
        measures.push(
            json!({"category": "all", "metric": "correct", "value": right,
            "n": graded, "of": r.items.len()}),
        );
    }
    if let Some(us) = r.ttft_us_mean() {
        measures.push(json!({"category": "all", "metric": "ttft_us", "value": us,
            "n": r.items.len(), "of": r.items.len()}));
    }
    let runs_body = json!({"runs": [{
        "id": run_id,
        "benchmark": r.suite.id,
        "system": r.model.id,
        "version": r.engine.version,
        "commit": r.engine.revision,
        "prompt_digest": r.suite.harness_sha256,
        "dataset_digest": r.suite.dataset_sha256,
        "store_digest": r.model.weights_sha256,
        "facts_digest": r.model.tokenizer_sha256,
        "temperature": r.sampling.temperature,
        "max_tokens": r.sampling.max_tokens,
        "questions": r.suite.items_total,
        "answered": r.suite.items_executed,
        "when": r.started_at,
        "ended": r.ended_at,
        "measures": measures,
        "qualified": report.qualified,
        "missing_evidence": report.missing_evidence,
        "receipt": r,
    }]});
    let runs_status = post(
        &client,
        format!("{api_base}/v1/research/runs"),
        token,
        &runs_body,
    )
    .await?;

    let mut attempts: Vec<Value> = Vec::new();
    if args.share_raw {
        require(consent, Scope::ShareRaw, "--share-raw")?;
        for it in &r.items {
            let output = it
                .output
                .as_deref()
                .ok_or_else(|| anyhow!("engine returned no raw output for item {}", it.id))?;
            attempts.push(json!({
                "benchmark": r.suite.id, "item": it.id, "model": r.model.id,
                "status": "complete", "response": output, "correct": it.correct,
                "source": "hanzo-cli-eval",
            }));
        }
    }
    let exp_body = json!({
        "experiments": [{
            "id": run_id, "kind": "benchmark", "subject": r.model.id, "task": r.suite.id,
            "git_sha": r.engine.revision,
            "lib_versions": {"engine": r.engine.version},
            "tags": ["open-science", r.suite.id, r.model.id],
            "meta": {"receipt_sha256": r.receipt_sha256, "qualified": report.qualified},
        }],
        "attempts": attempts,
    });
    let experiments_status = post(
        &client,
        format!("{api_base}/v1/research/experiments"),
        token,
        &exp_body,
    )
    .await?;

    let grant_status = if args.public {
        require(consent, Scope::Publish, "--public")?;
        let trainable = if consent.allows(Scope::Training)? {
            json!(true)
        } else {
            Value::Null
        };
        let body = json!({"id": run_id, "kind": "run", "visibility": "public",
            "publishable": true, "trainable": trainable});
        Some(
            post(
                &client,
                format!("{api_base}/v1/research/grants"),
                token,
                &body,
            )
            .await?,
        )
    } else {
        None
    };

    Ok(SubmissionReceipt {
        run_id,
        runs_status,
        experiments_status,
        grant_status,
        visibility: if grant_status.is_some() {
            "public"
        } else {
            "private"
        }
        .to_string(),
        qualified: report.qualified,
        shared_raw_samples: args.share_raw,
    })
}

fn resolve_engine_url(explicit: Option<&str>) -> String {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("HANZO_ENGINE_URL")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ENGINE_URL.to_string())
}

fn or_nm<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| NOT_MEASURED.to_string(), |v| v.to_string())
}

pub fn format_report(report: &EvalReport) -> String {
    let r = &report.receipt;
    let verdict = if report.qualified {
        "qualified".green().to_string()
    } else {
        format!(
            "unverifiable (missing: {})",
            report.missing_evidence.join(", ")
        )
        .yellow()
        .to_string()
    };
    let (right, graded) = r.correctness();
    let correct = if graded == 0 {
        NOT_MEASURED.to_string()
    } else {
        format!(
            "{right}/{graded} graded ({} not graded)",
            r.items.len() - graded
        )
    };
    let rate =
        |v: Option<f64>| v.map_or_else(|| NOT_MEASURED.to_string(), |v| format!("{v:.1} tok/s"));
    let mut out = format!("{} ({verdict})\n", "Open Science Local Verification".bold());
    out.push_str(&format!("  receipt     {}\n", r.receipt_sha256));
    out.push_str(&format!(
        "  model       {} quant={}\n",
        r.model.id,
        or_nm(r.model.quantization.as_deref())
    ));
    out.push_str(&format!(
        "  digests     weights={} tokenizer={}\n",
        or_nm(r.model.weights_sha256.as_deref()),
        or_nm(r.model.tokenizer_sha256.as_deref())
    ));
    out.push_str(&format!(
        "  engine      {} revision={}\n",
        r.engine.version,
        or_nm(r.engine.revision.as_deref())
    ));
    out.push_str(&format!(
        "  suite       {} ({}/{} items executed)\n",
        r.suite.id, r.suite.items_executed, r.suite.items_total
    ));
    out.push_str(&format!("  correct     {correct}\n"));
    out.push_str(&format!(
        "  decode      {} · prefill {} · ttft {}\n",
        rate(r.decode_tok_per_sec()),
        rate(r.prefill_tok_per_sec()),
        r.ttft_us_mean()
            .map_or_else(|| NOT_MEASURED.to_string(), |us| format!("{us} us"))
    ));
    match &report.submission {
        Some(s) => out.push_str(&format!(
            "  submitted   visibility={} qualified={} raw_samples={} (runs={}, experiments={}, grant={})\n",
            s.visibility,
            s.qualified,
            if s.shared_raw_samples { "shared" } else { "omitted" },
            s.runs_status,
            s.experiments_status,
            or_nm(s.grant_status)
        )),
        None => out.push_str("  visibility  local-only (private; re-run with --submit to upload)\n"),
    }
    out
}

/// Entrypoint for `hanzo eval <model> [--submit [--public] [--share-raw]]`.
pub async fn run(cfg: &mut Config, args: EvalArgs) -> Result<()> {
    let consent = Store::default_path()?;
    for s in &args.grant_consent {
        consent.set(*s, true)?;
    }
    for s in &args.revoke_consent {
        consent.set(*s, false)?;
    }
    let token = if args.submit {
        Some(resolve_submit_token(cfg, std::env::var("HANZO_API_KEY").ok().as_deref()).await?)
    } else {
        None
    };
    let api_origin = Some(network::active(cfg).api).filter(|a| !a.is_empty());
    let report = execute_eval(
        &args,
        &resolve_engine_url(args.engine_url.as_deref()),
        api_origin.as_deref(),
        token.as_deref(),
        &consent,
    )
    .await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
