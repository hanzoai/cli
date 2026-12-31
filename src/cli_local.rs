//! Local runtime, node, wallet and custody commands.

use clap::Subcommand;
use std::path::PathBuf;

use crate::cli_subcommands::{
    AppCommands, ChainCommands, HostCommands, MineCommands, NetworkCommands, ProofCommands,
    ServiceCommands, ValidateCommands, WalletCommands,
};
use crate::commands;
use crate::commands::lifecycle::units::{parse_cpus, parse_disk_mb, parse_memory_mb};

#[derive(Subcommand)]
pub(crate) enum LocalCommands {
    /// Start the local Hanzo runtime without deploying Cloud or apps
    Start {
        #[arg(long, default_value = "4", value_parser = parse_cpus)]
        cpus: u32,
        #[arg(long, default_value = "4096", value_parser = parse_memory_mb)]
        memory: u64,
        #[arg(long = "disk-size", default_value = "32768", value_parser = parse_disk_mb)]
        disk_size: u64,
        #[arg(long)]
        native: bool,
        #[arg(long, help = commands::lifecycle::runtime::RUNC_WARNING)]
        allow_runc: bool,
        #[arg(long, env = "HANZO_STRICT_REGISTRY")]
        strict_registry: bool,
    },
    /// Restart the local Hanzo runtime and restore previously running workloads
    Restart {
        #[arg(long, default_value = "4", value_parser = parse_cpus)]
        cpus: u32,
        #[arg(long, default_value = "4096", value_parser = parse_memory_mb)]
        memory: u64,
        #[arg(long = "disk-size", default_value = "32768", value_parser = parse_disk_mb)]
        disk_size: u64,
        #[arg(long, value_name = "IMAGE", default_value = commands::up::CLOUD)]
        cloud: String,
        #[arg(long, value_name = "SUBSYSTEMS", env = "CLOUD_ENABLE_STAGED")]
        staged: Option<String>,
        #[arg(long, value_name = "URL", env = "CLOUD_IAM_ISSUER")]
        iam_issuer: Option<String>,
        #[arg(long, value_name = "URL", env = "CLOUD_AI_BASE_URL")]
        ai_base_url: Option<String>,
        #[arg(long, env = "HANZO_STRICT_REGISTRY")]
        strict_registry: bool,
        #[arg(long)]
        native: bool,
        #[arg(long, help = commands::lifecycle::runtime::RUNC_WARNING)]
        allow_runc: bool,
    },
    /// Reset local Hanzo dev environment state
    Reset {
        #[arg(long)]
        all: bool,
    },
    /// Start, stop, restart, and inspect local Hanzo platform services
    Service {
        #[command(subcommand)]
        command: Option<ServiceCommands>,
    },
    /// Start, stop, list, and inspect logs for local user applications
    App {
        #[command(subcommand)]
        command: Option<AppCommands>,
    },
    /// The local cloud host — serve cloud commands from a checkout
    Host {
        #[command(subcommand)]
        command: HostCommands,
    },
    /// Network selection, local `hanzod` node operations, and sovereign networks
    Network {
        #[command(subcommand)]
        command: NetworkCommands,
    },
    /// Wallet identity — PQ cloud custody (KMS/MPC) or local keychain
    Wallet {
        #[command(subcommand)]
        command: WalletCommands,
    },
    /// Opt in to or out of the embedded chain (`hanzo-chain`)
    Chain {
        #[command(subcommand)]
        command: ChainCommands,
    },
    /// Non-exportable KMS remote signing, verification, key custody, and sealed org secrets
    Kms {
        #[command(subcommand)]
        command: commands::kms::KmsCommands,
    },
    /// Native release verification: immutable SHA pinning, SHA-256 checksums, and updater signing
    Release {
        #[command(subcommand)]
        command: commands::release::ReleaseCommands,
    },
    /// Show local 3-layer system status and cloud fleet health
    Status {
        #[arg(long)]
        infer: bool,
        #[arg(long)]
        local: bool,
    },
    /// Roll back the local runtime to the last completed blueprint
    Rollback {
        #[arg(long, help = commands::lifecycle::runtime::RUNC_WARNING)]
        allow_runc: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Converge local 3-layer Hanzo infrastructure to match desired state
    Reconcile {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        native: bool,
        #[arg(long, help = commands::lifecycle::runtime::RUNC_WARNING)]
        allow_runc: bool,
        #[arg(long)]
        json: bool,
    },
    /// Verify cryptographic compute receipts, local node provenance, cluster attestation, or release integrity
    Verify {
        file: Option<PathBuf>,
        #[arg(long, conflicts_with_all = ["file", "attest", "offline"])]
        releases: bool,
        #[arg(long, conflicts_with_all = ["file", "releases"])]
        attest: bool,
        #[arg(long)]
        offline: bool,
        #[arg(long, default_value_t = 3600)]
        max_age_secs: i64,
        #[arg(long)]
        no_replay: bool,
        #[arg(long)]
        json: bool,
    },
    /// A shell on a Hanzo machine over Hanzo ZT or Cloudflare Access
    Ssh {
        machine: String,
        #[arg(short = 'l', long)]
        user: Option<String>,
        #[arg(long, value_enum, default_value_t)]
        via: commands::ssh::Via,
        #[command(flatten)]
        signer: commands::link::Signer,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Scan local files for exposed secrets
    Scan { path: PathBuf },
    /// Look at a file in the terminal: images, PDFs, documents, tables, code, video
    Preview {
        path: PathBuf,
        #[arg(long)]
        tui: bool,
    },
    /// Participate as a production `hanzod` blockchain validator (`start`, `stop`, `status`, `stake`; `admin` org owner only on mainnet/testnet/devnet)
    Validate {
        #[command(subcommand)]
        command: ValidateCommands,
    },
    /// Mine OSS/free-tier AI inference and compute workloads via `hanzod`
    Mine {
        #[command(subcommand)]
        command: MineCommands,
    },
    /// Generate, verify, and inspect ML-DSA-65-signed verifiable workload receipts & proofs
    Prove {
        #[command(subcommand)]
        command: ProofCommands,
    },
    /// Inspect metered workload receipts, rewards, and payout balances
    Earnings {
        #[arg(long)]
        network: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        local: bool,
        #[arg(long)]
        json: bool,
    },
    /// Read this machine's knowledge graph and sync it to `/v1/knowledge`
    Knowledge {
        #[command(subcommand)]
        command: commands::graph::GraphCommands,
    },
}
