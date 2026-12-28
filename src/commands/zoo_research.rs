//! Human-facing views over the Zoo client. All comparisons and gate decisions
//! are server projections. Do not mix cohorts or recompute certification here.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use hanzo_client::zoo::publication::PublishRequest;
use hanzo_client::zoo::research::{
    Axis, Collection, Filters, FleetQuery, GateUpdate, ModelCard, Resource, Selection,
    StatusUpdate, View,
};
use hanzo_client::zoo_types::ScopeQuery;
use hanzo_client::{Http, ZooClient};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Args)]
pub(crate) struct Filter {
    /// Exact model identifier
    #[arg(value_name = "MODEL")]
    model: Option<String>,
    #[command(flatten)]
    page: Page,
}

#[derive(Clone, Debug, Args)]
struct Page {
    /// Evaluation domain
    #[arg(long)]
    domain: Option<String>,
    /// Exact benchmark name
    #[arg(long)]
    benchmark: Option<String>,
    /// Maximum results on this page
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    limit: Option<u32>,
    /// Continue at a Zoo cursor
    #[arg(long)]
    cursor: Option<String>,
}

impl Page {
    fn filters(self, model: Option<String>) -> Filters {
        Filters {
            model,
            domain: self.domain,
            benchmark: self.benchmark,
            limit: self.limit,
            cursor: self.cursor,
        }
    }
}

#[derive(Clone, Debug, Args)]
pub(crate) struct Scores {
    /// Restrict the comparison to one metric
    #[arg(long)]
    metric: Option<String>,
    /// Evaluation track, as reported by Science
    #[arg(long)]
    track: Option<String>,
    #[command(flatten)]
    page: Page,
}

impl Scores {
    fn selection(self, model: Option<String>, view: View) -> Selection {
        Selection {
            view,
            filters: self.page.filters(model),
            track: self.track,
            metric: self.metric,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ResourceAxis {
    Latency,
    Memory,
    Cost,
    ActiveParameters,
}

impl From<ResourceAxis> for Axis {
    fn from(axis: ResourceAxis) -> Self {
        match axis {
            ResourceAxis::Latency => Self::Latency,
            ResourceAxis::Memory => Self::Memory,
            ResourceAxis::Cost => Self::Cost,
            ResourceAxis::ActiveParameters => Self::ActiveParameters,
        }
    }
}

#[derive(Clone, Debug, Subcommand)]
pub(crate) enum Research {
    /// Show release policy, gate definitions and current portfolio health
    Status,
    /// Show live family coverage, releases and source availability
    Portfolio,
    /// List generations or inspect one generation by identifier
    Generations { generation: Option<String> },
    /// Trace the parents and transformations of one model
    Lineage { model: String },
    /// Inspect exact model artifacts, file formats and checksums
    Artifacts { model: String },
    /// Inspect one checkpoint or registered specimen
    Specimen { id: String },
    /// Follow upstream specimen links
    Ancestors { id: String },
    /// Follow downstream specimen links
    Descendants { id: String },
    /// List registered research hypotheses
    Hypotheses(Filter),
    /// List experiments from Science
    Experiments(Filter),
    /// Inspect evaluation results
    Evaluations(Filter),
    /// Inspect model optimization evidence
    Optimizations(Filter),
    /// Compare two or more models within matching benchmark cohorts
    Compare {
        #[arg(required = true, num_args = 2.., value_name = "MODEL")]
        models: Vec<String>,
        #[command(flatten)]
        scores: Scores,
    },
    /// List measurements with source, metric, track and cohort
    Benchmarks {
        model: Option<String>,
        #[command(flatten)]
        scores: Scores,
    },
    /// Show server rankings separately for each compatible cohort
    Leaderboard {
        model: Option<String>,
        #[command(flatten)]
        scores: Scores,
    },
    /// Show accuracy versus resource use within a benchmark cohort
    Pareto {
        model: Option<String>,
        /// Resource axis for efficient points
        #[arg(long, value_enum, default_value = "latency")]
        axis: ResourceAxis,
        #[command(flatten)]
        scores: Scores,
    },
    /// List published or authorized research papers
    Papers(Filter),
    /// Find scientific claims and their evidence
    Claims(Filter),
    /// Find independently recorded replications
    Replications(Filter),
    /// Show Zoo's current gate definitions and format receipts
    Gates { model: String },
    /// Read release certification and exit nonzero unless Zoo confirms it
    Verify { model: String },
    /// Retrieve experimental and release receipts
    Receipts(Filter),
    /// Inspect published, withheld or blocked releases
    Releases(Filter),
    /// Active IAM project controller declarations, including host, model and explicit autonomy. No worker claims.
    Who,
    /// Inspect private workers, jobs and recorded attribution through Hanzo IAM
    Fleet {
        /// Include historical observations alongside current fleet activity
        #[arg(long)]
        history: bool,
        /// Exact model under development
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        status: Option<String>,
        /// Inclusive lower bound in RFC3339
        #[arg(long)]
        since: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: Option<u32>,
        /// Resume from next_cursor using the same filters
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Inspect the Zoo Network research projection
    Network(Filter),
    /// List research contributions
    Contributions(Filter),
    /// List scientific challenges
    Challenges(Filter),
    /// Inspect independent verification evidence
    Verifications(Filter),
    /// List research rewards separately from compute settlement
    Rewards(Filter),
    /// Show your project's private revision history
    Revisions {
        model: Option<String>,
        #[arg(long, default_value="1", value_parser=clap::value_parser!(u32).range(1..))]
        page: u32,
    },
    /// Record private model lineage with optional Science run and compute job IDs
    AddRevision {
        /// Private model card JSON file, or - for stdin
        #[arg(long)]
        file: PathBuf,
    },
    /// Export reviewed claims for an exact release. Requires --include-private and IAM publication permission.
    Publish {
        /// Exact model ID
        model: String,
        /// Reviewed JSON containing subject_digest and the complete replacement claims, summary or gate disclosure
        #[arg(long)]
        file: PathBuf,
    },
    /// Withdraw one claim by ID. Public display stops until the remaining claims are reviewed.
    Retract {
        /// Exact model ID
        model: String,
        /// Claim ID from the private publication receipt
        #[arg(long)]
        claim_id: String,
    },
    /// Change a project's release status, job or blockers
    UpdateModel {
        model: String,
        /// JSON status update file, or - for stdin
        #[arg(long)]
        file: PathBuf,
    },
    /// Attach format receipts for server verification
    UpdateGate {
        model: String,
        /// JSON gate update file, or - for stdin
        #[arg(long)]
        file: PathBuf,
    },
}

fn input<T: DeserializeOwned>(path: &Path) -> Result<T> {
    const MAX: u64 = 1024 * 1024;
    let mut bytes = vec![];
    let read: Box<dyn Read> = if path == Path::new("-") {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(std::fs::File::open(path).context("opening Zoo input")?)
    };
    read.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX as usize, "Zoo update exceeds 1 MiB");
    serde_json::from_slice(&bytes).context("invalid Zoo update document")
}

fn print(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut *out, value)?;
    writeln!(out)?;
    Ok(())
}

fn text(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

pub(crate) fn is_generation(id: &str) -> bool {
    id.trim()
        .to_ascii_lowercase()
        .strip_prefix("zen")
        .is_some_and(|n| {
            !n.starts_with('0') && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
}

pub(crate) async fn show_generation(
    client: &ZooClient<Http>,
    scope: &ScopeQuery,
    id: &str,
    as_json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let result = client.resource(Resource::Generation, id, scope).await?;
    let models = result
        .get("models")
        .and_then(Value::as_array)
        .context("Zoo did not return this generation's models")?;
    if as_json {
        return print(out, &result);
    }
    writeln!(out, "{} · {} visible models", text(id), models.len())?;
    for m in models {
        let id = m
            .get("id")
            .and_then(Value::as_str)
            .context("missing model identifier")?;
        writeln!(
            out,
            "{} · {}",
            text(id),
            text(m["status"].as_str().unwrap_or("status unavailable"))
        )?;
        for f in m["formats"].as_array().into_iter().flatten() {
            writeln!(
                out,
                "  {} · {}/{} gates",
                text(f["format"].as_str().unwrap_or("format unavailable")),
                f["gates_passed"],
                f["gates_total"]
            )?;
        }
    }
    Ok(())
}

pub(crate) async fn run(
    client: &ZooClient<Http>,
    scope: &ScopeQuery,
    cmd: Research,
    as_json: bool,
    out: &mut impl Write,
) -> Result<()> {
    use Research::*;
    let scores = match cmd {
        Status => return print(out, &client.status(scope).await?),
        Portfolio => {
            let page = client.portfolio(scope).await?;
            if as_json {
                return print(out, &page);
            }
            writeln!(out, "{} model records · {}", page.total, page.visibility)?;
            print(out, &page.sources)?;
            return print(out, &page.details.get("families"));
        }
        Generations { generation: None } => return print(out, &client.generations(scope).await?),
        Generations {
            generation: Some(id),
        } => return show_generation(client, scope, &id, as_json, out).await,
        Lineage { model } => {
            return print(
                out,
                &client.resource(Resource::Lineage, &model, scope).await?,
            )
        }
        Artifacts { model } => {
            return print(
                out,
                &client.resource(Resource::Artifacts, &model, scope).await?,
            )
        }
        Specimen { id } => {
            return print(out, &client.resource(Resource::Specimen, &id, scope).await?)
        }
        Ancestors { id } => {
            return print(
                out,
                &client.resource(Resource::Ancestors, &id, scope).await?,
            )
        }
        Descendants { id } => {
            return print(
                out,
                &client.resource(Resource::Descendants, &id, scope).await?,
            )
        }
        Who => return super::science_who::zoo_who(client.scientists(scope).await?, as_json, out),
        Fleet {
            model,
            status,
            since,
            history,
            limit,
            cursor,
        } => {
            let query = FleetQuery {
                model,
                status,
                since,
                history,
                limit,
                cursor,
            };
            let mut page = client.fleet_page(&query, scope).await?;
            super::science_who::project_workers(&mut page, chrono::Utc::now())?;
            return print(out, &page);
        }
        Revisions { model, page } => {
            return print(out, &client.revisions(model.as_deref(), page, scope).await?)
        }
        AddRevision { file } => {
            return print(
                out,
                &client
                    .add_revision(&input::<ModelCard>(&file)?, scope)
                    .await?,
            )
        }
        Publish { model, file } => {
            let req = input::<PublishRequest>(&file)?;
            return print(out, &client.publish(&model, &req, scope).await?);
        }
        Retract { model, claim_id } => {
            return print(out, &client.retract(&model, &claim_id, scope).await?);
        }
        UpdateModel { model, file } => {
            return print(
                out,
                &client
                    .update_model(&model, &input::<StatusUpdate>(&file)?, scope)
                    .await?,
            )
        }
        UpdateGate { model, file } => {
            return print(
                out,
                &client
                    .update_gate(&model, &input::<GateUpdate>(&file)?, scope)
                    .await?,
            )
        }
        Gates { model } if is_generation(&model) => {
            return show_generation(client, scope, &model, as_json, out).await
        }
        Verify { model } if is_generation(&model) => {
            bail!("Use an exact model ID from hanzo zoo show {model}")
        }
        Gates { ref model } | Verify { ref model } => {
            let report = client.gates(model, scope).await?;
            let release = &report.model;
            if as_json || matches!(cmd, Gates { .. }) {
                print(out, &report)?;
            } else {
                writeln!(out, "{} · {}", text(&release.id), text(&release.status))?;
                for f in release.formats.iter().flatten() {
                    writeln!(
                        out,
                        "{} · {}/{} gates · {}",
                        text(&f.format),
                        f.gates_passed,
                        f.gates_total,
                        if f.certified {
                            "certified"
                        } else {
                            "uncertified"
                        }
                    )?;
                }
                if let Some(blockers) = release.details.get("blockers") {
                    print(out, blockers)?;
                }
            }
            if matches!(cmd, Verify { .. }) && release.certified != Some(true) {
                bail!("Zoo has not certified this release");
            }
            return Ok(());
        }
        Compare { models, scores } => scores.selection(None, View::Compare(models)),
        Benchmarks { model, scores } => scores.selection(model, View::Results),
        Leaderboard { model, scores } => scores.selection(model, View::Leaderboard),
        Pareto {
            model,
            axis,
            scores,
        } => scores.selection(model, View::Pareto(axis.into())),
        collection => {
            let (kind, filter) = match collection {
                Hypotheses(f) => (Collection::Hypotheses, f),
                Experiments(f) => (Collection::Experiments, f),
                Evaluations(f) => (Collection::Evaluations, f),
                Papers(f) => (Collection::Papers, f),
                Claims(f) => (Collection::Claims, f),
                Replications(f) => (Collection::Replications, f),
                Releases(f) => (Collection::Releases, f),
                Receipts(f) => (Collection::Receipts, f),
                Optimizations(f) => (Collection::Optimizations, f),
                Network(f) => (Collection::Network, f),
                Contributions(f) => (Collection::Contributions, f),
                Challenges(f) => (Collection::Challenges, f),
                Verifications(f) => (Collection::Verifications, f),
                Rewards(f) => (Collection::Rewards, f),
                _ => unreachable!(),
            };
            return print(
                out,
                &client
                    .evidence(kind, &filter.page.filters(filter.model), scope)
                    .await?,
            );
        }
    };
    let results = client.benchmarks(&scores, scope).await?;
    if as_json || results.data.is_empty() {
        return print(out, &results);
    }
    writeln!(
        out,
        "COHORT\tBENCHMARK\tTRACK\tMODEL\tMETRIC\tVALUE\tRANK\tFRONTIER\tSOURCE"
    )?;
    for row in &results.data {
        let attr = |k: &str| match row.details.get(k) {
            Some(Value::String(s)) => text(s),
            None | Some(Value::Null) => String::from("—"),
            Some(v) => v.to_string(),
        };
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            text(&row.cohort),
            text(&row.benchmark),
            text(&row.track),
            text(&row.model),
            text(&row.metric),
            row.value,
            attr("rank"),
            attr("frontier"),
            attr("source")
        )?;
    }
    if let Some(next) = results
        .details
        .get("next_cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        writeln!(out, "Next cursor  {}", text(next))?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn publication_commands_require_a_review_document_or_exact_claim() {
    use super::zoo_types::ZooArgs;
    use clap::{Args, FromArgMatches};
    let cmd = ZooArgs::augment_args(clap::Command::new("zoo"));
    cmd.clone().debug_assert();
    let parse = |args: &[&str]| {
        cmd.clone()
            .try_get_matches_from(args.iter().copied())
            .and_then(|m| ZooArgs::from_arg_matches(&m))
    };
    let publish = parse(&[
        "zoo",
        "publish",
        "model",
        "--file",
        "-",
        "--include-private",
    ])
    .unwrap();
    assert!(publish.include_private);
    assert!(parse(&["zoo", "publish", "model", "--weights", "-"]).is_err());
    assert!(parse(&["zoo", "publish", "model"]).is_err());
    assert!(parse(&["zoo", "retract", "model", "--include-private"]).is_err());
    let claim = "10".repeat(32);
    assert!(parse(&[
        "zoo",
        "retract",
        "model",
        "--claim-id",
        &claim,
        "--include-private"
    ])
    .is_ok());
}

#[cfg(test)]
#[test]
fn who_is_separate_from_managed_fleet_access() {
    use super::zoo_types::{ZooArgs, ZooCommand};
    use clap::{Args, FromArgMatches};
    let cmd = ZooArgs::augment_args(clap::Command::new("zoo"));
    let args = ZooArgs::from_arg_matches(
        &cmd.clone()
            .try_get_matches_from(["zoo", "who", "--json"])
            .unwrap(),
    )
    .unwrap();
    assert!(!args.include_private && args.json);
    assert!(matches!(
        args.command,
        Some(ZooCommand::Research(Research::Who))
    ));
    assert!(cmd
        .try_get_matches_from(["zoo", "who", "--history"])
        .is_err());
}
