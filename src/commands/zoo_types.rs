//! Clap argument definitions and validated enums for `hanzo zoo`.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value};

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[value(rename_all = "lowercase")]
pub enum GenerationStage {
    Research,
    Training,
    Qat,
    Gating,
    Staged,
    Evaluating,
    Qualifying,
    Blocked,
    Failed,
    Held,
    Withdrawn,
    Superseded,
    Public,
    Private,
}

impl GenerationStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Training => "training",
            Self::Qat => "qat",
            Self::Gating => "gating",
            Self::Staged => "staged",
            Self::Evaluating => "evaluating",
            Self::Qualifying => "qualifying",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Held => "held",
            Self::Withdrawn => "withdrawn",
            Self::Superseded => "superseded",
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[value(rename_all = "lowercase")]
pub enum UpdateKind {
    Milestone,
    Training,
    Gate,
    Release,
    Blocker,
    Note,
}

impl UpdateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Milestone => "milestone",
            Self::Training => "training",
            Self::Gate => "gate",
            Self::Release => "release",
            Self::Blocker => "blocker",
            Self::Note => "note",
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[value(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

/// Top-level `hanzo zoo` arguments. Bare `hanzo zoo` runs `overview`.
#[derive(Args, Debug, Clone)]
pub struct ZooArgs {
    #[command(subcommand)]
    pub command: Option<ZooCommand>,

    /// Target organization override (falls back to `--as` / `HANZO_ORG`)
    #[arg(long = "org", value_name = "ORG", global = true)]
    pub zoo_org: Option<String>,

    /// Include private generations, runs, and org/personal resources (requires IAM access)
    #[arg(long = "include-private", global = true)]
    pub include_private: bool,

    /// Emit machine-readable JSON (or NDJSON for `watch`)
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ZooCommand {
    #[command(flatten)]
    Research(super::zoo_research::Research),
    /// Aggregated Global AI Zoo summary (`GET /v1/zoo/overview`)
    Overview,

    /// List registered families with generation readiness (`GET /v1/zoo/families`)
    Families {
        /// Filter by canonical species ID (e.g. `zen`, `kai`, `enso`, `sekai`, `jin`, `satori`, `zoo`, `search`, `guard`, `agents`)
        #[arg(long, value_name = "SPECIES")]
        species: Option<String>,
        /// Filter by family alias
        #[arg(long, value_name = "FAMILY")]
        family: Option<String>,
        /// Free-text search query
        #[arg(short = 'q', long = "query", value_name = "QUERY")]
        query: Option<String>,
    },

    /// Inspect one AI species and its generations (`GET /v1/zoo/families/{species}`)
    Family {
        /// Canonical species ID (e.g. `zen`, `kai`, `enso`, `satori`)
        #[arg(value_name = "SPECIES")]
        species: String,
    },

    /// Deep view of one generation with docs, formats, 12/12 gates, and runs (`GET /v1/zoo/families/{species}/generations/{gen}`)
    Gen {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`, `zen6`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Read a private branch with --include-private
        #[arg(long, value_name = "TRACK", requires = "include_private")]
        track: Option<String>,
    },

    /// Filterable status update timeline across species & generations (`GET /v1/zoo/updates`)
    Updates {
        /// Filter by species ID
        #[arg(long, value_name = "SPECIES")]
        species: Option<String>,
        /// Filter by family ID
        #[arg(long, value_name = "FAMILY")]
        family: Option<String>,
        /// Filter by generation ID
        #[arg(long = "gen", value_name = "GEN")]
        gen: Option<String>,
        /// Filter by update kind
        #[arg(long, value_enum, ignore_case = true)]
        kind: Option<UpdateKind>,
        /// Maximum updates to return (1..=200)
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },

    /// List Model Zoo entries with benchmark scores and radar axes (`GET /v1/zoo/models`)
    Models {
        /// Filter by model family
        #[arg(long, value_name = "FAMILY")]
        family: Option<String>,
        /// Filter by status
        #[arg(long, value_name = "STATUS")]
        status: Option<String>,
        /// Free-text search query
        #[arg(short = 'q', long = "query", value_name = "QUERY")]
        query: Option<String>,
    },

    /// Inspect one Zoo model by ID (`GET /v1/zoo/models/{id}`)
    #[command(name = "show", visible_alias = "model")]
    Model {
        /// Model identifier
        #[arg(value_name = "ID")]
        id: String,
    },

    /// Explore training, evolution, inference, and benchmark runs (`GET /v1/zoo/runs`)
    Runs {
        /// Filter by study ID
        #[arg(long, value_name = "STUDY")]
        study: Option<String>,
        /// Filter by system / model identifier
        #[arg(long, value_name = "SYSTEM")]
        system: Option<String>,
        /// Filter by model ID
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Filter by domain
        #[arg(long, value_name = "DOMAIN")]
        domain: Option<String>,
        /// Filter by benchmark ID
        #[arg(long, value_name = "BENCHMARK")]
        benchmark: Option<String>,
        /// Filter by scientist / actor
        #[arg(long, value_name = "SCIENTIST")]
        scientist: Option<String>,
        /// Filter by outcome
        #[arg(long, value_name = "OUTCOME")]
        outcome: Option<String>,
        /// Free-text search query
        #[arg(short = 'q', long = "query", value_name = "QUERY")]
        query: Option<String>,
        /// Maximum runs per page (1..=200)
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Pagination cursor from a previous `runs` response
        #[arg(long, value_name = "CURSOR")]
        cursor: Option<String>,
    },

    /// List indexed training & evaluation datasets (`GET /v1/zoo/datasets`)
    Datasets {
        /// Filter by domain
        #[arg(long, value_name = "DOMAIN")]
        domain: Option<String>,
        /// Free-text search query
        #[arg(short = 'q', long = "query", value_name = "QUERY")]
        query: Option<String>,
    },

    /// Browse the zoo.network Open Network Social Commons, or inspect one artifact (`GET /v1/zoo/commons[/{id}]`)
    Commons {
        /// Optional artifact ID for detail view
        #[arg(value_name = "ID")]
        id: Option<String>,
        /// Filter by artifact kind (`weight`, `mem`, `agent`, `dataset`, `policy`, `system`, `study`)
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Filter by compatible model ID
        #[arg(long = "compatible-model", value_name = "MODEL")]
        compatible_model: Option<String>,
        /// Free-text search query
        #[arg(short = 'q', long = "query", value_name = "QUERY")]
        query: Option<String>,
    },

    /// List Shared Memory Banks, or inspect one bank by ID (`GET /v1/zoo/memory-banks[/{id}]`)
    #[command(name = "memory", visible_alias = "memory-banks")]
    MemoryBanks {
        /// Optional memory bank ID for detail view
        #[arg(value_name = "ID")]
        id: Option<String>,
        /// Filter by memory bank kind
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Filter by compatible model ID
        #[arg(long = "compatible-model", value_name = "MODEL")]
        compatible_model: Option<String>,
        /// Free-text search query
        #[arg(short = 'q', long = "query", value_name = "QUERY")]
        query: Option<String>,
    },

    /// Open network federated DSO training status (`GET /v1/zoo/federated`)
    Federated,

    /// Live Zoo/Hanzo L1, Q-Chain, and Quasar consensus status (`GET /v1/zoo/chain`)
    Chain,

    /// Liveness & upstream readiness of `/v1/zoo` (`GET /v1/zoo/health`)
    Health,

    /// Watch authorized catalog snapshots and changes over SSE. Use `zoo fleet` for job and worker evidence.
    Watch {
        /// Optional species filter
        #[arg(long, value_name = "SPECIES")]
        species: Option<String>,
        /// Optional family filter
        #[arg(long, value_name = "FAMILY")]
        family: Option<String>,
    },

    /// Subscribe to native Zoo publication notices or replay them from a bus cursor
    Stream {
        /// For scoped snapshots, use zoo watch instead
        #[arg(long, value_name = "SPECIES")]
        species: Option<String>,
        /// For scoped snapshots, use zoo watch instead
        #[arg(long, value_name = "FAMILY")]
        family: Option<String>,
        /// Durable bus sequence cursor to resume/replay from (`0` = live tail)
        #[arg(long, value_name = "SEQ", default_value_t = 0)]
        cursor: u64,
        /// Perform one-shot binary `POST /v1/zap` cursor replay catch-up and exit
        #[arg(long = "replay-once")]
        replay_once: bool,
    },

    /// Print the canonical interactive Zoo Dashboard URL (`GET /v1/zoo/dashboard`), optionally opening it
    Dashboard {
        /// Open the dashboard URL in your default browser
        #[arg(long)]
        open: bool,
    },

    /// Update private generation metadata, owner and blockers (`PUT /v1/zoo/families/{species}/generations/{gen}`)
    #[command(name = "gen-update", visible_alias = "update-gen")]
    UpdateGen {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Lifecycle stage
        #[arg(long, value_enum, ignore_case = true)]
        stage: Option<GenerationStage>,
        /// Concise generation summary
        #[arg(long, value_name = "TEXT")]
        summary: Option<String>,
        /// Owner handle or team
        #[arg(long, value_name = "OWNER")]
        owner: Option<String>,
        /// Active workstream name
        #[arg(long, value_name = "WORKSTREAM")]
        workstream: Option<String>,
        /// Markdown documentation body
        #[arg(long = "docs-markdown", value_name = "MARKDOWN")]
        docs_markdown: Option<String>,
        /// Next milestone description
        #[arg(long = "next-milestone", value_name = "TEXT")]
        next_milestone: Option<String>,
        /// Count of BF16 hanzo-gate checks passed
        #[arg(long = "bf16-gates", hide = true, value_name = "N")]
        bf16_gates: Option<i64>,
        /// Count of quantized hanzo-gate checks passed
        #[arg(long = "quant-gates", hide = true, value_name = "N")]
        quant_gates: Option<i64>,
        /// Total gate count in the certification program (e.g. 12)
        #[arg(long = "gate-total", hide = true, value_name = "N")]
        gate_total: Option<i64>,
        /// Gate certification program name (e.g. `hanzo-gate-dual-12`)
        #[arg(long = "gate-program", hide = true, value_name = "PROGRAM")]
        gate_program: Option<String>,
        /// Whether published SHA256SUMS have been verified (`true` or `false`)
        #[arg(long = "sha256-verified", hide = true, value_name = "BOOL")]
        sha256_verified: Option<bool>,
        /// Blocker description (repeat `--blocker` for multiple blockers)
        #[arg(long = "blocker", value_name = "TEXT")]
        blocker: Option<Vec<String>>,
        /// Gate receipt reference (repeat `--receipt-ref` for multiple refs)
        #[arg(long = "receipt-ref", hide = true, value_name = "REF")]
        receipt_ref: Option<Vec<String>>,
        /// Save private metadata. Public export requires independent review.
        #[arg(long, value_enum, ignore_case = true)]
        visibility: Option<Visibility>,
        /// Update this branch using its holder and live fencing token
        #[arg(long,value_name="TRACK",requires_all=["holder","fencing_token"])]
        track: Option<String>,
        /// Monotonic lease fencing token for fenced writes
        #[arg(long = "fencing-token", value_name = "N")]
        fencing_token: Option<u64>,
        /// Lease holder identifier for fenced writes
        #[arg(long, value_name = "ID")]
        holder: Option<String>,
    },

    /// Append a timestamped status update to a generation (`POST /v1/zoo/families/{species}/generations/{gen}/updates`)
    #[command(name = "post-update")]
    PostUpdate {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Update kind
        #[arg(long, value_enum, ignore_case = true)]
        kind: UpdateKind,
        /// Short headline for the update
        #[arg(long, value_name = "TITLE")]
        title: String,
        /// Detailed update body
        #[arg(long, value_name = "BODY", default_value = "")]
        body: String,
        /// Optional git commit SHA
        #[arg(long = "commit", value_name = "SHA")]
        commit: Option<String>,
        /// Optional receipt URL or reference
        #[arg(long = "receipt", value_name = "URL")]
        receipt: Option<String>,
        /// Optional JSON object of structured metrics (e.g. `'{"bf16_pass":12}'`)
        #[arg(long = "metrics", value_name = "JSON")]
        metrics: Option<String>,
        /// Save private metadata. Public export requires independent review.
        #[arg(long, value_enum, ignore_case = true)]
        visibility: Option<Visibility>,
    },

    /// Atomically claim a generation lease with TTL and monotonic fencing token (`POST /v1/zoo/families/{species}/generations/{gen}/claim`)
    Claim {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Lease holder identifier (worker/agent/operator)
        #[arg(long, value_name = "ID")]
        holder: Option<String>,
        /// Description of the work being performed under this lease
        #[arg(long, value_name = "DESC")]
        work: Option<String>,
        /// Node hostname executing the work
        #[arg(long, value_name = "HOST")]
        node: Option<String>,
        /// Associated GPU/science job ID
        #[arg(long = "job-id", value_name = "ID")]
        job_id: Option<String>,
        /// Lease TTL in seconds
        #[arg(long, value_name = "SECS")]
        ttl: Option<u64>,
        /// Optional parallel racing branch track (default empty = exclusive release lock)
        #[arg(long, value_name = "NAME")]
        track: Option<String>,
        /// Force-steal an existing active lease (increments fencing token)
        #[arg(long)]
        force: bool,
    },

    /// Renew an active generation lease by fencing token (`POST /v1/zoo/families/{species}/generations/{gen}/renew`)
    Renew {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Monotonic fencing token returned by `claim`
        #[arg(long = "fencing-token", value_name = "N")]
        fencing_token: u64,
        /// Lease holder identifier
        #[arg(long, value_name = "ID")]
        holder: Option<String>,
        /// Extended TTL in seconds
        #[arg(long, value_name = "SECS")]
        ttl: Option<u64>,
        /// Updated work description
        #[arg(long, value_name = "DESC")]
        work: Option<String>,
        /// Updated associated job ID
        #[arg(long = "job-id", value_name = "ID")]
        job_id: Option<String>,
        /// Optional parallel racing branch track (default empty = exclusive release lock)
        #[arg(long, value_name = "NAME")]
        track: Option<String>,
    },

    /// Release an active generation lease (`POST /v1/zoo/families/{species}/generations/{gen}/release`)
    Release {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Monotonic fencing token returned by `claim`
        #[arg(long = "fencing-token", value_name = "N")]
        fencing_token: Option<u64>,
        /// Lease holder identifier
        #[arg(long, value_name = "ID")]
        holder: Option<String>,
        /// Optional parallel racing branch track (default empty = exclusive release lock)
        #[arg(long, value_name = "NAME")]
        track: Option<String>,
        /// Force-release even if held by another holder/token
        #[arg(long)]
        force: bool,
    },

    /// Per-weight Release Audit Matrix across the lineage (`GET /v1/zoo/release-index`)
    #[command(name = "release-index")]
    ReleaseIndex {
        /// Filter by canonical species ID
        #[arg(long, value_name = "SPECIES")]
        species: Option<String>,
        /// Filter by family ID
        #[arg(long, value_name = "FAMILY")]
        family: Option<String>,
        /// Filter by human confirmation state (`true` or `false`)
        #[arg(long, value_name = "BOOL")]
        confirmed: Option<bool>,
    },

    /// Record a per-weight release audit artifact (`POST /v1/zoo/families/{species}/generations/{gen}/audits`)
    Audit {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Artifact coordinate in `format:repo` form (e.g. `ptq1_0:zenlm/zen7-mini-35b-a3b-GGUF`)
        #[arg(long, value_name = "FORMAT:REPO")]
        artifact: String,
        /// Immutable repository revision (40 or 64 hex digits)
        #[arg(long = "hf-revision", value_name = "REVISION")]
        hf_revision: String,
        /// Verified SHA-256 hex digest of the audited weight artifact
        #[arg(long, value_name = "HEX")]
        sha256: String,
        /// Gate certification program name (e.g. `hanzo-gate-dual-12`)
        #[arg(long = "gate-program", value_name = "PROGRAM")]
        gate_program: Option<String>,
        /// Number of gates passed
        #[arg(long = "gates-passed", value_name = "N")]
        gates_passed: Option<i64>,
        /// Total gates in the program
        #[arg(long = "gates-total", value_name = "N")]
        gates_total: Option<i64>,
        /// Measured decode throughput in tokens/sec
        #[arg(long = "decode-tok-s", value_name = "TOK_S")]
        decode_tok_s: Option<f64>,
        /// Measured peak VRAM footprint in GiB
        #[arg(long = "peak-vram-gib", value_name = "GIB")]
        peak_vram_gib: Option<f64>,
        /// Whether Hugging Face remote checksum matches (`true` or `false`)
        #[arg(long = "hf-match", value_name = "BOOL")]
        hf_match: Option<bool>,
        /// JSON object of measured checks, each with status, measured_sha256 and a Science receipt digest
        #[arg(long, value_name = "JSON")]
        checks: String,
        /// Optional parallel racing branch track
        #[arg(long, value_name = "TRACK")]
        track: Option<String>,
    },

    /// Confirm (or revoke confirmation of) an audited weight artifact (`POST /v1/zoo/families/{species}/generations/{gen}/confirm`)
    Confirm {
        /// Canonical species ID (e.g. `zen`)
        #[arg(value_name = "SPECIES")]
        species: String,
        /// Generation ID (e.g. `zen7`)
        #[arg(value_name = "GEN")]
        gen: String,
        /// Artifact coordinate in `format:repo` form
        #[arg(long, value_name = "FORMAT:REPO")]
        artifact: String,
        /// Audited artifact SHA-256 hex digest
        #[arg(long, value_name = "HEX")]
        sha256: String,
        /// Exact evidence_digest reviewed in `hanzo zoo gen --include-private`
        #[arg(long = "evidence-digest", value_name = "HEX")]
        evidence_digest: String,
        /// Optional sign-off note
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Revoke an existing confirmation instead of confirming
        #[arg(long)]
        revoke: bool,
    },
}

/// Parse an optional JSON-object CLI flag (`--metrics` or `--checks`) into a map.
pub fn parse_json_object(raw: Option<&str>, flag: &str) -> Result<Option<Map<String, Value>>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let val: Value =
        serde_json::from_str(s).with_context(|| format!("invalid JSON for {flag}: {s:?}"))?;
    match val {
        Value::Object(map) => Ok(Some(map)),
        _ => bail!("{flag} must be a JSON object (e.g. '{{\"identity\": \"pass\"}}')"),
    }
}

/// Parse an optional `--metrics <json>` argument into a JSON object map.
pub fn parse_metrics_json(raw: Option<&str>) -> Result<Option<Map<String, Value>>> {
    parse_json_object(raw, "--metrics")
}
