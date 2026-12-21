use clap::Subcommand;
use std::path::PathBuf;

use crate::{commands, iam};

#[derive(Subcommand)]
pub(crate) enum McpCommands {
    /// Diagnose MCP clients, native computer control, ZAP router, and browser extension
    Doctor {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Self-repair browser native messaging registrations before checking
        #[arg(long)]
        fix: bool,
    },
    /// Configure Hanzo MCP for one or all local AI clients (`all`, `hanzo`, `codex`, `claude`, `claude-desktop`, `cursor`, `gemini`, `antigravity`)
    Install {
        /// Target client (`all` configures every supported local AI client)
        #[arg(default_value = "all")]
        target: String,
        /// Optional path to the hanzo-mcp binary to register
        #[arg(long)]
        binary: Option<PathBuf>,
        /// Preview changes without writing files
        #[arg(long)]
        dry_run: bool,
    },
    /// Print or reset this user's browser pairing code for ZAP
    Pair {
        #[arg(long)]
        reset: bool,
    },
    /// Build tgrep's trigram index for a directory
    Index {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Serve a single explicitly shared browser tab over stdio
    Share {
        #[arg(long)]
        browser: String,
        #[arg(long)]
        tab: String,
        #[arg(long)]
        url: String,
    },
    /// Run a Kai action via hanzo-mcp
    Kai {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Connect this machine to Hanzo Cloud (`wss://api.hanzo.ai/v1/node/connect`) for mobile, cloud agents, and third-party MCP clients
    Connect {
        /// Cloud WebSocket node endpoint (defaults to wss://api.hanzo.ai/v1/node/connect)
        #[arg(long)]
        url: Option<String>,
        /// Stable node identifier within your org (defaults to `<hostname>-mcp`)
        #[arg(long)]
        node_id: Option<String>,
        /// Human-readable display name shown in mobile/console
        #[arg(long)]
        name: Option<String>,
        /// Optional comma-separated subset of tools to expose remotely (default: all)
        #[arg(long)]
        tools: Option<String>,
        /// Verify cloud handshake, print connected node info, and exit
        #[arg(long)]
        once: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ServiceCommands {
    /// Start a local platform service (`cloud`, `engine`, `iam`, `datastore`, `analytics`, `insights`, `storage`, `commerce`)
    Start { name: String },
    /// Stop a local platform service
    Stop { name: String },
    /// Restart a local platform service
    Restart { name: String },
    /// List local platform services and their status
    #[command(visible_alias = "ls", alias = "status")]
    List {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum AppCommands {
    /// Start a registered application (by name/prefix, or current directory if omitted)
    Start { name: Option<String> },
    /// Stop a registered application (by name/prefix, or current directory if omitted)
    Stop { name: Option<String> },
    /// List registered local applications
    #[command(visible_alias = "ls", alias = "ps")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// View or follow logs for a local application
    Logs {
        name: Option<String>,
        #[arg(short = 'f', long = "follow")]
        follow: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ModelCommands {
    /// Pull model weights into the shared local cache
    Pull {
        model: String,
        #[arg(long, default_value = "local")]
        node: String,
    },
    /// Run local inference or start serving a model (`hanzo model run <model> [prompt...]`)
    Run {
        model: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    /// List cached and active local AI models
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Serve a model on a local `/v1` inference endpoint
    Serve {
        model: String,
        #[arg(long, value_name = "FILE")]
        overlay: Option<String>,
        #[arg(last = true, allow_hyphen_values = true)]
        passthrough: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum AuthCommands {
    /// Sign in (defaults to Hanzo IAM; pass `--provider <name>` for another provider)
    Login {
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        /// Provider to sign in with (defaults to `hanzo`; or `claude`, `chatgpt`, `agy`, `cursor`, `openai`, `anthropic`, `pick`)
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
        #[arg(long, value_name = "ACCOUNT", conflicts_with = "token")]
        account: Option<String>,
    },
    /// Sign out one identity (the active one by default), or every identity with `--all`
    Logout {
        #[arg(value_name = "IDENTITY")]
        identity: Option<String>,
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        #[arg(long)]
        all: bool,
    },
    /// Who is signed in: the active identity and its org (`--json` is what `hanzo-mcp` answers)
    Whoami {
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        /// Print the identity as JSON
        #[arg(long)]
        json: bool,
    },
    /// Every identity this machine holds, the active one marked
    List {
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        /// Print the identities as JSON
        #[arg(long)]
        json: bool,
    },
    /// Make an identity (`owner/name`) the active one for every tool on this machine, and/or set the default organization context (`<org>`)
    Switch {
        /// Identity (`owner/name`) or organization (`<org>`) to switch to
        #[arg(value_name = "TARGET")]
        identity: Option<String>,
        /// Persist default organization context (`X-Org-Id`) for subsequent commands
        #[arg(long = "org", value_name = "ORG", conflicts_with = "clear_org")]
        context_org: Option<String>,
        /// Clear persisted organization override back to the active identity's home org
        #[arg(long)]
        clear_org: bool,
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
    },
    /// Print the active identity's short-lived access token, and nothing else
    Token {
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        #[arg(long)]
        network: Option<String>,
    },
    /// Request a short-lived OpenSSH user certificate from Hanzo IAM (`/v1/iam/ssh/certificate`)
    #[command(name = "ssh-cert")]
    SshCert {
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        #[arg(long)]
        network: Option<String>,
        /// Private key path (defaults to `~/.ssh/hanzo_ed25519`; generated if absent)
        #[arg(long, value_name = "PATH")]
        key: Option<std::path::PathBuf>,
        /// Requested certificate lifetime (e.g. `1h`, `4h`, `8h`)
        #[arg(long, default_value = "4h")]
        ttl: String,
        /// Target audience embedded in `aud@hanzo.ai` (defaults to `hanzo-git`)
        #[arg(long, default_value = "hanzo-git")]
        audience: String,
        /// Optional comma-separated IP/CIDR list for the `source-address` critical option
        #[arg(long, value_name = "CIDR")]
        source_address: Option<String>,
        /// Override the IAM issuer origin (defaults to the active brand's IAM origin)
        #[arg(long, value_name = "URL")]
        issuer: Option<String>,
        /// Upsert a managed PQ SSH stanza for `ssh.hanzo.ai`, `git.zt`, and `ssh.*.hanzo` in `~/.ssh/config`
        #[arg(long)]
        configure_ssh: bool,
        /// Print the certificate issuance metadata as JSON
        #[arg(long)]
        json: bool,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand)]
pub(crate) enum SshKeyCommands {
    /// List SSH public keys registered for your Hanzo IAM identity / org
    #[command(alias = "ls")]
    List {
        #[arg(long, env = "HANZO_API_URL", default_value = commands::ssh_key::DEFAULT_API_URL)]
        api: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        #[arg(long)]
        json: bool,
    },
    /// Add an SSH public key to Hanzo IAM / Hanzo Factory via `/v1/git/keys` (defaults to ~/.ssh/id_ed25519.pub)
    Add {
        /// Path to the `.pub` public key file, or `-` to read from stdin
        #[arg(value_name = "KEY_FILE")]
        key_file: Option<PathBuf>,
        /// Key label shown in Hanzo IAM / Factory
        #[arg(short = 't', long)]
        title: Option<String>,
        /// Register as a deploy key scoped to a single repository (org admin only)
        #[arg(long)]
        repo: Option<String>,
        /// Mark a deploy key read-only (pull/clone only, no push)
        #[arg(long)]
        read_only: bool,
        #[arg(long, env = "HANZO_API_URL", default_value = commands::ssh_key::DEFAULT_API_URL)]
        api: String,
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        #[arg(long)]
        json: bool,
    },
    /// Delete an SSH public key by ID (e.g. `key_7c2e` from `hanzo ssh-key list`)
    #[command(alias = "rm")]
    Delete {
        /// Key ID (`key_...`) from `hanzo ssh-key list`
        id: String,
        #[arg(long, env = "HANZO_API_URL", default_value = commands::ssh_key::DEFAULT_API_URL)]
        api: String,
        #[arg(long, default_value_t = iam::paths::DEFAULT_BRAND.to_string())]
        brand: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ConfigCommands {
    List,
    Get {
        key: String,
    },
    Set {
        key: String,
        value: String,
    },
    #[command(hide = true)]
    Profile,
}

#[derive(Subcommand)]
pub(crate) enum EngineCommands {
    Pull {
        model: String,
        #[arg(long, default_value = "local")]
        node: String,
    },
    #[command(visible_alias = "ls")]
    List,
    Serve {
        model: String,
        #[arg(long, value_name = "FILE")]
        overlay: Option<String>,
        #[arg(last = true, allow_hyphen_values = true)]
        passthrough: Vec<String>,
    },
    Up,
    Down,
    Status,
}

#[derive(Subcommand)]
pub(crate) enum BotCommands {
    #[command(visible_alias = "start", alias = "serve", alias = "up")]
    Gateway {
        #[arg(long, default_value_t = 19001)]
        port: u16,
        #[arg(long, default_value = "zen-nano")]
        model: String,
        #[arg(long, default_value = "http://127.0.0.1:1234")]
        engine_url: String,
        #[arg(long)]
        force: bool,
    },
    #[command(visible_alias = "chat", alias = "say")]
    Ask {
        message: String,
        #[arg(long, default_value = "zen-nano")]
        model: String,
        #[arg(long, default_value = "http://127.0.0.1:1234")]
        engine_url: String,
        #[arg(long)]
        json: bool,
    },
    #[command(visible_alias = "computer")]
    Browser {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    Status {
        #[arg(long, default_value = "http://127.0.0.1:1234")]
        engine_url: String,
        #[arg(long, default_value_t = 19001)]
        port: u16,
    },
}

#[derive(Subcommand)]
pub(crate) enum RunnerCommands {
    Start,
}

#[derive(Subcommand)]
pub(crate) enum ChainCommands {
    Up { network: String },
    Status,
    Down,
}

#[derive(Subcommand)]
pub(crate) enum HostCommands {
    Start,
    Status,
    Stop,
    Serve {
        #[arg(default_value = "cloud")]
        service: String,
        #[arg(last = true, allow_hyphen_values = true)]
        passthrough: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum UpCommands {
    #[command(alias = "dashboard", alias = "ui")]
    Console,
    #[command(alias = "ps")]
    Status,
    /// Print the local dev Root CA path, `.zt` DNS responder, and shell TLS exports
    /// (self-contained — no OS keychain changes)
    Ca {
        /// Print only shell export statements (suitable for `eval "$(hanzo up ca --env)"`)
        #[arg(long, conflicts_with_all = ["path", "json"])]
        env: bool,
        /// Print only the local Root CA certificate path
        #[arg(long, conflicts_with_all = ["env", "json"])]
        path: bool,
        /// Emit structured JSON
        #[arg(long, conflicts_with_all = ["env", "path"])]
        json: bool,
    },
    /// Show what `hanzo up` with the same flags would do on this machine — its
    /// blueprint digest, steps and their progress, downloads and privileges —
    /// changing nothing
    Plan {
        /// Emit structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Apply the last blueprint that completed on this machine (changes what
    /// runs, deletes nothing)
    Rollback,
    Down {
        #[arg(long, alias = "all", conflicts_with_all = ["cloud", "all_workloads"])]
        vm: bool,
        #[arg(long, conflicts_with_all = ["vm", "all_workloads"])]
        cloud: bool,
        #[arg(long, conflicts_with_all = ["vm", "cloud"])]
        all_workloads: bool,
    },
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        runtime_only: bool,
    },
    #[command(external_subcommand)]
    Service(Vec<String>),
}

#[derive(Subcommand)]
pub(crate) enum SandboxCommands {
    /// Run a coding agent in an isolated sandbox (matches `sbx run <agent>`)
    Run(Box<commands::cloud_sessions::SessionArgs>),
    /// Execute a command inside the Seatbelt kernel sandbox (or `--vm` Linux microVM)
    Exec {
        /// Boot a disposable Linux guest without project mounts or guest networking by default
        #[arg(long)]
        vm: bool,
        /// Enable network access for the guest
        #[arg(long, requires = "vm")]
        allow_net: bool,
        /// Change the Seatbelt working directory. For guest mounts use `hanzo vm run --mount`
        #[arg(short = 'C', long, conflicts_with = "vm")]
        cd: Option<PathBuf>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Run a sandboxed headless browser computer-use capture & local Zen-Nano audit on a URL
    #[command(visible_alias = "browse", alias = "inspect")]
    Computer {
        url: String,
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(long, default_value = "http://127.0.0.1:1234")]
        engine_url: String,
    },
    /// List active sandboxes & agent workspaces
    #[command(alias = "ls", alias = "ps")]
    List,
    /// Explore container environments, sandbox templates, and model catalog
    Explore,
    /// Start an isolated sandbox environment (`hanzo sandbox start [name]`)
    Start {
        name: Option<String>,
        #[arg(long)]
        image: Option<String>,
        #[arg(long, default_value = "local")]
        node: String,
    },
    /// Stop a running sandbox environment (`hanzo sandbox stop [name]`)
    Stop { name: Option<String> },
    /// Launch an environment from a template
    Launch {
        template: String,
        #[arg(long, default_value = "local")]
        node: String,
    },
    /// Show the models the fleet's engines report on `/v1/devices`
    Models,
    /// Pull model weights targeting a specific node
    Pull {
        model: String,
        #[arg(long, default_value = "local")]
        node: String,
    },
    /// Load model weights into memory across the cluster fleet
    Load {
        #[arg(long, default_value = "all")]
        node: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Open the interactive fleet operations console
    #[command(alias = "dashboard", alias = "console")]
    Ui,
}

#[derive(Subcommand)]
pub(crate) enum NetworkCommands {
    List,
    Current,
    Use {
        name: String,
    },
    /// Show local `hanzod` version, native Dev runtime health, routes, and catalog
    Status {
        /// Emit raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage local `hanzod` Dev sessions persisted in SQLite
    Sessions {
        #[command(subcommand)]
        command: Option<crate::commands::daemon::SessionCommand>,
    },
    /// Drive local `hanzod` computer-control route (read and act ops)
    Computer {
        #[arg(value_name = "ACTION")]
        action: Option<String>,
        #[arg(long, value_name = "JSON")]
        data: Option<String>,
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        #[arg(long)]
        approve: bool,
        #[arg(long)]
        json: bool,
    },
    Add {
        name: String,
        #[arg(long)]
        network_id: u64,
        #[arg(long)]
        chain_id: Option<u64>,
        #[arg(long)]
        rpc: String,
        #[arg(long)]
        api: String,
        #[arg(long)]
        iam: Option<String>,
        #[arg(long)]
        explorer: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        activate: bool,
    },
    /// Discover this machine's unified cryptographic node identity and hardware/runtime capabilities
    Discover {
        #[arg(long)]
        json: bool,
    },
    /// Join a Hanzo decentralized cloud network with a signed Ed25519 admission envelope
    Join {
        /// Target network name (defaults to the active network)
        network: Option<String>,
        /// Execution classes to contribute (repeatable, e.g. --class inference --class gpu)
        #[arg(long = "class", value_name = "CLASS")]
        classes: Vec<String>,
        /// Declared daily availability window in hours
        #[arg(long)]
        hours_per_day: Option<f64>,
        /// Build and sign the admission envelope locally without calling the network API
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Leave a Hanzo decentralized cloud network and optionally revoke this node's Ed25519 keypair
    Leave {
        /// Target network name (defaults to the active network)
        network: Option<String>,
        /// Skip graceful mining drain on local `hanzod` before leaving
        #[arg(long)]
        no_drain: bool,
        /// Revoke and remove this machine's local Ed25519 device keypair
        #[arg(long)]
        revoke_key: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ContributeCommands {
    /// Inspect current opt-in resource contribution consent, caps, and node capabilities
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enable opt-in resource contribution with explicit consent and resource limits
    #[command(visible_alias = "set", alias = "on", alias = "start")]
    Enable {
        /// Execution classes to contribute (repeatable, e.g. --class inference --class cuda)
        #[arg(long = "class", value_name = "CLASS")]
        classes: Vec<String>,
        /// Maximum CPU cores dedicated to contributed workloads
        #[arg(long)]
        max_cpu_cores: Option<usize>,
        /// Maximum memory in GiB dedicated to contributed workloads
        #[arg(long)]
        max_memory_gb: Option<u32>,
        /// Maximum GPU utilization percentage (1..=100)
        #[arg(long)]
        max_gpu_percent: Option<u8>,
        /// Maximum hours per day to contribute (0 < h <= 24)
        #[arg(long)]
        hours_per_day: Option<f64>,
        /// Optional contribution schedule window (e.g. `off-peak`, `22:00-06:00`, `always`)
        #[arg(long)]
        schedule: Option<String>,
        /// Target network name (defaults to active network)
        #[arg(long)]
        network: Option<String>,
        /// Explicit opt-in consent authorizing local compute contribution
        #[arg(long, visible_alias = "yes")]
        consent: bool,
        /// Fail if local `hanzod` cannot immediately sync the contribution policy
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        json: bool,
    },
    /// Disable resource contribution, revoke consent, and drain active mining workloads
    #[command(visible_alias = "off", alias = "stop", alias = "revoke")]
    Disable {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ValidateCommands {
    /// Start participating as a blockchain validator via local `hanzod` (`hanzo-chain`)
    Start {
        /// Target network (`mainnet`, `testnet`, `devnet`; defaults to active network)
        network: Option<String>,
        /// Validator commission rate in basis points (0..=10000; e.g. 500 = 5.00%)
        #[arg(long, default_value_t = 500)]
        commission_bps: u16,
        #[arg(long)]
        json: bool,
    },
    /// Stop local blockchain validator participation on `hanzod`
    Stop {
        #[arg(long)]
        json: bool,
    },
    /// Show local blockchain validator and chain sync status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Sign and submit a validator stake intent via local `hanzod` or Hanzo Cloud
    Stake {
        /// Stake amount (positive decimal, e.g. `1000` or `2500.5`)
        #[arg(long)]
        amount: String,
        /// Target network (defaults to active network)
        #[arg(long)]
        network: Option<String>,
        /// Validator commission rate in basis points (0..=10000)
        #[arg(long, default_value_t = 500)]
        commission_bps: u16,
        /// Build and verify the Ed25519-signed stake envelope locally without submitting
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum MineCommands {
    /// Start mining AI inference/compute workloads via local `hanzod`
    Start {
        /// Optional model to serve while mining
        #[arg(long)]
        model: Option<String>,
        /// Target network name (defaults to active network)
        #[arg(long)]
        network: Option<String>,
        /// Maximum concurrent workloads to accept
        #[arg(long, default_value_t = 1)]
        max_concurrency: u32,
        #[arg(long)]
        json: bool,
    },
    /// Stop mining AI workloads on local `hanzod`
    Stop {
        #[arg(long)]
        json: bool,
    },
    /// Show current mining status from local `hanzod`
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ProofCommands {
    /// Generate an Ed25519-signed, metered compute receipt with replay-protected nonce
    Generate {
        #[arg(long)]
        workload_id: String,
        #[arg(long)]
        model: String,
        #[arg(long, default_value_t = 0)]
        input_tokens: u64,
        #[arg(long, default_value_t = 0)]
        output_tokens: u64,
        #[arg(long, default_value_t = 0)]
        compute_ms: u64,
        #[arg(long)]
        network: Option<String>,
        /// Optional path to write the signed JSON receipt
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Verify a signed compute receipt's digest, Ed25519 signature, freshness, and replay ledger
    Verify {
        /// Path to the JSON receipt file
        file: PathBuf,
        /// Maximum receipt age in seconds (0 disables expiry check)
        #[arg(long, default_value_t = 3600)]
        max_age_secs: i64,
        /// Record and enforce single-use `(node_id, nonce)` replay protection
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        check_replay: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show verifiable workload proof status, receipt counts, and replay ledger summary
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Inspect locally recorded metered compute receipts and totals
    Receipts {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum LinkCommands {
    Host {
        #[arg(requires = "target")]
        name: Option<String>,
        #[arg(requires = "name")]
        target: Option<String>,
        #[command(flatten)]
        signer: commands::link::Signer,
        #[command(flatten)]
        install: commands::link::Install,
    },
    Dial {
        service: String,
        #[arg(value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
        #[command(flatten)]
        signer: commands::link::Signer,
        #[command(flatten)]
        install: commands::link::Install,
    },
    Status {
        #[command(flatten)]
        signer: commands::link::Signer,
    },
    Rm {
        name: String,
        #[command(flatten)]
        signer: commands::link::Signer,
    },
    Grant {
        folder: PathBuf,
    },
    Revoke {
        folder: PathBuf,
    },
    Folders,
    /// Inspect, export, diff, and sync `~/.hanzo/dev/AGENTS.md` across linked machines
    Instructions {
        #[command(subcommand)]
        command: commands::link::instructions::InstructionsCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum WalletCommands {
    Show,
    Address,
    Create {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        local: bool,
        #[arg(long, default_value = "kms")]
        custody: String,
    },
    Import {
        secret: String,
        #[arg(long)]
        name: Option<String>,
    },
    Use {
        address: String,
    },
    List,
}

#[derive(Subcommand)]
pub(crate) enum MemoryCommands {
    /// Compile a `.hmem` memory bank on the shared `gpu-jobs` queue with dual decontam gate
    Train(Box<commands::memory::TrainArgs>),
    /// Validate a local `.hmem` bank and publish it to `POST /v1/memory/banks`
    Publish(Box<commands::memory::PublishArgs>),
    /// List marketplace `.hmem` memory banks (`GET /v1/memory/banks`)
    List(commands::memory::ListArgs),
    /// Purchase metered or license access to a memory bank (`POST /v1/memory/banks/{id}/purchase`)
    Buy(commands::memory::BuyArgs),
    /// Fetch/verify a `.hmem` bank and mount it live on a Hanzo engine (`POST /v1/memory/banks/mount`)
    Mount(commands::memory::MountArgs),
    /// Unmount a `.hmem` memory bank from a Hanzo engine (`POST /v1/memory/banks/unmount`)
    Unmount(commands::memory::UnmountArgs),
    /// Inspect creator royalties and payouts (`GET /v1/memory/banks/earnings`)
    Earnings(commands::memory::EarningsArgs),
    #[command(external_subcommand)]
    Other(Vec<String>),
}
