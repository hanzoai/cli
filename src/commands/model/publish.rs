//! Publish only through the Rust packager. Its gatekeeper owns full
//! checkpoint measurement, release policy, public file selection and readback.
//! A local model-eval summary is never a publication receipt.

use crate::commands::launch;
use crate::commands::model::eval::REQUIRED_GATES_TOTAL;
use anyhow::{anyhow, ensure, Context, Result};
use chrono::DateTime;
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const PACKAGER_ENV: &str = "HANZO_PACKAGER_BIN";
const RECONCILE: &str =
    "Publication outcome unknown. Check the release ledger and Hub revision before retrying.";

#[derive(Args, Clone, Debug)]
pub struct PublishArgs {
    /// Primary checkpoint directory, with its release stamp, gate receipts and SHA256SUMS
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Independently qualified checkpoint of the same variant in the partner format
    #[arg(long, value_name = "DIR")]
    pub paired_dir: PathBuf,

    /// Third independently qualified format. Zen 7 requires BF16 and both serving formats.
    #[arg(long, value_name = "DIR")]
    pub third_dir: Option<PathBuf>,

    /// Exact Hanzo Zoo model ID for the release decision, required with --confirm-publish
    #[arg(long, value_name = "ID", value_parser = release_model)]
    pub zoo_model: Option<String>,

    /// Exact destination in the model profile
    #[arg(long, value_name = "ORG/REPO")]
    pub repo: String,

    /// Variant recorded by the gatekeeper, e.g. flagship
    #[arg(long)]
    pub variant: String,

    /// Primary format recorded by the gatekeeper, e.g. bf16
    #[arg(long)]
    pub format: String,

    /// Shared gate and packaging profile with an explicit public release policy
    #[arg(long, value_name = "FILE")]
    pub profile: PathBuf,

    /// Optional assertion of the primary DIR/SHA256SUMS path
    #[arg(long, value_name = "FILE")]
    pub checksums: Option<PathBuf>,

    /// Permit a profile-approved destination outside zenlm for a non-Zen model
    #[arg(long)]
    pub allow_non_zenlm_org: bool,

    /// Validate the local checkpoints without contacting the Hub
    #[arg(
        long,
        conflicts_with = "confirm_publish",
        required_unless_present = "confirm_publish"
    )]
    pub dry_run: bool,

    /// Verify the set locally, then publish the primary with rollback pinning and readback
    #[arg(long, requires = "zoo_model")]
    pub confirm_publish: bool,

    /// Emit the validated receipt without process logs or private paths
    #[arg(long)]
    pub json: bool,
}

fn incompatible_format(s: &str, format: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    // HIP-0904 retires Q2_0 and PQ2_0. MLX is a separate serving format.
    lower.contains("q2_0")
        || ((lower.contains("mlx-2bit") || lower.contains("mlx_2bit"))
            && !matches!(format, "mlx" | "mlx-2bit"))
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['.', '-'])
        && !s.ends_with(['.', '-'])
        && !s.contains("..")
        && !s.contains("--")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

// The release authority has not opened this generation for distribution.
// A locally edited profile cannot grant that permission.
fn held_generation(id: &str) -> bool {
    let name = id.to_ascii_lowercase();
    let suffix = name
        .strip_prefix("zen8")
        .or_else(|| name.strip_prefix("zen-8"));
    name == "satori"
        || suffix.is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '_', '.']))
}

fn release_model(id: &str) -> Result<String, &'static str> {
    let generation = id
        .to_ascii_lowercase()
        .strip_prefix("zen")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if id.len() > 160
        || !id.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !valid_name(id)
        || generation
        || held_generation(id)
    {
        return Err("Use an exact releasable Zoo model ID, not a generation or repository");
    }
    Ok(id.to_owned())
}

fn check_destination(args: &PublishArgs, profile: &Value) -> Result<String> {
    let family = profile["family"]
        .as_str()
        .context("Missing profile family")?;
    ensure!(profile["schema_version"] == "hanzo-model-profile/v1"
        && valid_name(family)
        && matches!(profile["publish_policy"].as_str(), Some("public_hf"|"public_after_12gates"))
        && profile["gate"]["core_gates"]["privacy_mode"] == "public",
        "The shared model profile must explicitly authorize public HF release and public evaluation");
    // Zen 7's embedded gate profile cannot supersede a hold in the supplied one.
    for section in ["gate", "packager"] {
        for field in ["family", "name", "publish_policy", "receipt_visibility"] {
            if let Some(value) = profile[section].get(field) {
                ensure!(
                    profile.get(field) == Some(value),
                    "Conflicting {section}.{field} in release profile"
                );
            }
        }
    }
    let (org, name) = args.repo.split_once('/').context("Expected ORG/REPO")?;
    ensure!(
        !held_generation(family) && !held_generation(name),
        "This generation is held for private research"
    );
    ensure!(
        [org, name, &args.variant, &args.format]
            .iter()
            .all(|s| valid_name(s))
            && !args.repo.to_ascii_lowercase().contains("qwen")
            && !incompatible_format(&args.repo, &args.format),
        "Invalid or retired release destination, variant or format"
    );
    ensure!(
        org == "zenlm"
            || (args.allow_non_zenlm_org
                && !family.to_ascii_lowercase().starts_with("zen")
                && !name.to_ascii_lowercase().starts_with("zen")),
        "Public Zen releases require a zenlm destination"
    );
    // The gatekeeper calls Zen 7's base variant flagship.
    let sku = if family == "zen7" && args.variant == "flagship" {
        "base"
    } else {
        &args.variant
    };
    ensure!(
        profile["packager"]["hf_repos"]
            .as_array()
            .is_some_and(|repos| repos.iter().any(|r| r["repo_id"] == args.repo
                && r["variant"] == sku
                && r["format"] == args.format)),
        "The profile does not list this exact destination, variant and format"
    );
    Ok(family.to_owned())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_digest(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && s.bytes().any(|b| b != b'0')
}

fn metadata(path: &Path) -> Result<Vec<u8>> {
    const MAX: u64 = 16 * 1024 * 1024;
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Expected a regular release metadata file"
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX, "Release metadata exceeds 16 MiB");
    Ok(bytes)
}

#[derive(Debug, PartialEq, Eq)]
struct Checkpoint {
    format: String,
    artifact: String,
    base: String,
    inventory: String,
    files: usize,
}

impl Checkpoint {
    fn read(dir: &Path, family: &str, variant: &str) -> Result<Self> {
        let stamp: Value =
            serde_json::from_slice(&metadata(&dir.join("zen_release_manifest.json"))?)?;
        ensure!(
            stamp["schema_version"] == "zen-release-manifest/v1"
                && stamp["hash_algorithm"] == "sha256-streaming-v2"
                && stamp["family"] == family
                && stamp["variant"] == variant,
            "Release stamp schema, family or variant mismatch"
        );
        let format = stamp["format"]
            .as_str()
            .filter(|s| valid_name(s))
            .context("Missing checkpoint format")?;
        let artifact = stamp["artifact_sha256"]
            .as_str()
            .filter(|s| valid_digest(s, 64))
            .context("Invalid artifact digest")?;
        let base = stamp["canonical_base_sha256"]
            .as_str()
            .filter(|s| valid_digest(s, 64))
            .context("Invalid base digest")?;
        let raw = metadata(&dir.join("SHA256SUMS"))?;
        let entries = std::str::from_utf8(&raw)?
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'));
        let mut files = 0;
        for entry in entries {
            let (sha, path) = entry
                .split_once(char::is_whitespace)
                .context("Invalid SHA256SUMS record")?;
            let path = path.trim();
            let path = path.strip_prefix('*').unwrap_or(path);
            let path = path.strip_prefix("./").unwrap_or(path);
            ensure!(
                valid_digest(&sha.to_ascii_lowercase(), 64)
                    && !path.contains(['\\', ':'])
                    && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
                    && !path.to_ascii_lowercase().contains("qwen")
                    && !incompatible_format(path, format),
                "Invalid, unsafe or retired inventory entry"
            );
            files += 1;
        }
        ensure!(files > 0, "Empty SHA256SUMS");
        let cfg = dir.join("config.json");
        if cfg.try_exists()? {
            ensure!(
                !incompatible_format(std::str::from_utf8(&metadata(&cfg)?)?, format),
                "Retired format in config.json"
            );
        }
        Ok(Self {
            format: format.to_owned(),
            artifact: artifact.to_owned(),
            base: base.to_owned(),
            inventory: digest(&raw),
            files,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    family: String,
    profile_digest: String,
    primary: Checkpoint,
    paired: Checkpoint,
    third: Option<Checkpoint>,
}

fn check_zen7_formats(variant: &str, formats: &[&str]) -> Result<()> {
    let other = match variant {
        "flagship" | "coder" | "cyber" => "nvfp4",
        "mini" => "gguf",
        _ => anyhow::bail!("Unrecognized Zen 7 release variant"),
    };
    ensure!(formats.len()==3 && ["bf16","mlx",other].iter().all(|f| formats.contains(f)),
        "Zen 7 requires BF16, MLX and {other} in distinct directories. Supply --paired-dir and --third-dir.");
    Ok(())
}

impl Request {
    fn read(args: &PublishArgs) -> Result<Self> {
        let bytes = metadata(&args.profile).context("Cannot read the shared profile")?;
        let profile: Value =
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid shared profile JSON"))?;
        let family = check_destination(args, &profile)?;
        if family == "zen7" {
            ensure!(
                args.third_dir.is_some(),
                "Zen 7 requires --third-dir for the master and both serving formats"
            );
        }
        let primary = Checkpoint::read(&args.dir, &family, &args.variant)
            .context("Invalid primary checkpoint")?;
        let paired = Checkpoint::read(&args.paired_dir, &family, &args.variant)
            .context("Invalid paired checkpoint")?;
        let third = args
            .third_dir
            .as_deref()
            .map(|path| Checkpoint::read(path, &family, &args.variant))
            .transpose()
            .context("Invalid third checkpoint")?;
        ensure!(
            primary.format == args.format,
            "The primary checkpoint must match --format"
        );
        let items: Vec<_> = [&primary, &paired]
            .into_iter()
            .chain(third.iter())
            .collect();
        let targets = profile["gate"]["targets"]
            .as_object()
            .context("Missing gate targets")?;
        for (i, item) in items.iter().enumerate() {
            ensure!(
                items[..i].iter().all(|other| other.format != item.format
                    && other.artifact != item.artifact
                    && other.base != item.base
                    && other.inventory != item.inventory),
                "Each format must use a distinct checkpoint and inventory"
            );
            ensure!(
                targets.values().any(|t| t["format"] == item.format),
                "Each format must be configured in the shared gate profile"
            );
        }
        if family == "zen7" {
            check_zen7_formats(
                &args.variant,
                &items.iter().map(|i| i.format.as_str()).collect::<Vec<_>>(),
            )?;
        }
        Ok(Self {
            family,
            profile_digest: digest(&bytes),
            primary,
            paired,
            third,
        })
    }
}

// No free-form messages, subprocess output or private evidence paths leave this boundary.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Evidence {
    family: String,
    variant: String,
    format: String,
    gate_profile_sha256: String,
    artifact_sha256: String,
    canonical_base_sha256: String,
    inventory_sha256: String,
    verified_count: usize,
    passed: u32,
    required: u32,
}

impl Evidence {
    fn matches(&self, expected: &Checkpoint, family: &str, variant: &str) -> bool {
        self.family == family
            && self.variant == variant
            && self.format == expected.format
            && self.artifact_sha256 == expected.artifact
            && self.canonical_base_sha256 == expected.base
            && self.inventory_sha256 == expected.inventory
            && self.verified_count == expected.files
            && self.required >= REQUIRED_GATES_TOTAL
            && self.passed == self.required
            && valid_digest(&self.gate_profile_sha256, 64)
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct GateEvidence {
    primary: Evidence,
    paired: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    third: Option<Evidence>,
}

// An offline receipt omits review evidence. A JSON null is neither an
// absent field nor a valid acknowledgement from an activated release.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

fn review_matches(activated: bool, subject: Option<&str>, verified: Option<bool>) -> bool {
    if activated {
        verified == Some(true) && subject.is_some_and(|id| valid_digest(id, 64))
    } else {
        subject.is_none() && verified.is_none()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    action: String,
    repo_id: String,
    variant: String,
    format: String,
    status: String,
    gate_evidence: GateEvidence,
    upload_files_count: usize,
    uploaded: bool,
    public_release_allowed: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    zoo_subject_sha256: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    science_reports_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verified_at_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    planned_stale_deletions: Option<Vec<String>>,
}

impl Receipt {
    fn check(&self, args: &PublishArgs, request: &Request, prior: Option<&Self>) -> Result<()> {
        ensure!(
            review_matches(prior.is_some(), self.zoo_subject_sha256.as_deref(), self.science_reports_verified),
            "Expected Zoo release approval and verified Science reports only on a confirmed publication"
        );
        let gates = &self.gate_evidence;
        let third_matches = match (&gates.third, &request.third) {
            (Some(evidence), Some(checkpoint)) => {
                evidence.gate_profile_sha256 == gates.primary.gate_profile_sha256
                    && evidence.matches(checkpoint, &request.family, &args.variant)
            }
            (None, None) => true,
            _ => false,
        };
        ensure!(
            self.action == "stage-hf"
                && self.repo_id == args.repo
                && self.variant == args.variant
                && self.format == args.format
                && (1..=request.primary.files).contains(&self.upload_files_count)
                && third_matches
                && gates.primary.gate_profile_sha256 == gates.paired.gate_profile_sha256
                && gates
                    .primary
                    .matches(&request.primary, &request.family, &args.variant)
                && gates
                    .paired
                    .matches(&request.paired, &request.family, &args.variant),
            "The packager receipt does not match every checkpoint and the requested release"
        );
        if let Some(local) = prior {
            let before = self.before_sha.as_deref().context(RECONCILE)?;
            let after = self.after_sha.as_deref().context(RECONCILE)?;
            let committed =
                DateTime::parse_from_rfc3339(self.timestamp_utc.as_deref().context(RECONCILE)?)?;
            let verified =
                DateTime::parse_from_rfc3339(self.verified_at_utc.as_deref().context(RECONCILE)?)?;
            ensure!(
                self.status == "PUBLISHED"
                    && self.uploaded
                    && self.public_release_allowed
                    && gates == &local.gate_evidence
                    && self.upload_files_count == local.upload_files_count
                    && valid_digest(before, 40)
                    && valid_digest(after, 40)
                    && after != before
                    && self
                        .planned_stale_deletions
                        .as_ref()
                        .is_some_and(Vec::is_empty)
                    && verified >= committed,
                RECONCILE
            );
        } else {
            ensure!(
                self.status == "LOCAL_PAIR_ONLY"
                    && !self.uploaded
                    && !self.public_release_allowed
                    && self.before_sha.is_none()
                    && self.after_sha.is_none()
                    && self.planned_stale_deletions.is_none()
                    && self.timestamp_utc.is_none()
                    && self.verified_at_utc.is_none(),
                "Expected a strictly local paired verification receipt"
            );
        }
        Ok(())
    }
}

fn packager_digest(bin: &Path) -> Result<[u8; 32]> {
    let mut file = fs::File::open(bin)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hasher.finalize().into())
}

fn check_packager(bin: &Path, require_third: bool, require_zoo: bool) -> Result<()> {
    let help = Command::new(bin)
        .arg("--help")
        .output()
        .context("Cannot inspect hanzo-packager")?;
    let advertises = |flag: &str| {
        [&help.stdout, &help.stderr]
            .iter()
            .any(|stream| String::from_utf8_lossy(stream).contains(flag))
    };
    ensure!(
        help.status.success()
            && [
                "hf-release",
                "stage-hf",
                "--paired-dir",
                "--profile",
                "--confirm-publish",
                "--skip-hf"
            ]
            .into_iter()
            .all(advertises),
        "Upgrade hanzo-packager to a release with mandatory paired verification"
    );
    ensure!(
        !require_third || advertises("--third-dir"),
        "Upgrade hanzo-packager to a release supporting --third-dir"
    );
    ensure!(
        !require_zoo
            || ["--zoo-model", "--zoo-cli", "--zoo-config", "--zoo-org"]
                .into_iter()
                .all(advertises),
        "Upgrade hanzo-packager to a release supporting an IAM-scoped Zoo review"
    );
    Ok(())
}

fn prepare(args: &mut PublishArgs) -> Result<()> {
    ensure!(
        args.dry_run != args.confirm_publish,
        "Select exactly one of --dry-run and --confirm-publish"
    );
    ensure!(
        !args.confirm_publish
            || args
                .zoo_model
                .as_deref()
                .is_some_and(|id| release_model(id).is_ok()),
        "Publication requires an exact --zoo-model ID"
    );
    let mut checked = Vec::<PathBuf>::new();
    for dir in [&mut args.dir, &mut args.paired_dir]
        .into_iter()
        .chain(args.third_dir.iter_mut())
    {
        ensure!(
            !dir.is_symlink() && dir.is_dir(),
            "Use real checkpoint directories"
        );
        *dir = dir
            .canonicalize()
            .context("Cannot resolve checkpoint directory")?;
        ensure!(dir.to_str().is_some(), "The packager requires UTF-8 paths");
        ensure!(
            checked
                .iter()
                .all(|other| !dir.starts_with(other) && !other.starts_with(&*dir)),
            "Use disjoint checkpoint directories"
        );
        checked.push(dir.clone());
    }
    args.profile = fs::canonicalize(&args.profile).context("Cannot resolve shared profile")?;
    ensure!(
        args.profile.to_str().is_some(),
        "The packager requires UTF-8 paths"
    );
    if let Some(checksums) = &args.checksums {
        ensure!(
            fs::canonicalize(checksums)? == args.dir.join("SHA256SUMS"),
            "--checksums must reference the primary DIR/SHA256SUMS"
        );
    }
    Ok(())
}

// These are selectors for the invoking CLI and its existing IAM context.
// Never copy credentials or resolve another installation through PATH.
struct ZooReview {
    cli: PathBuf,
    config: PathBuf,
    org: Option<String>,
}

impl ZooReview {
    fn resolve(config: &Path, org: Option<&str>) -> Result<Self> {
        let cli = std::env::current_exe().context("Cannot resolve the invoking Hanzo CLI")?;
        let config = config
            .canonicalize()
            .context("Select an existing Hanzo CLI configuration for the Zoo review")?;
        ensure!(
            [&cli, &config]
                .into_iter()
                .all(|path| path.is_absolute() && path.is_file() && path.to_str().is_some()),
            "Use an installed CLI and a configuration with UTF-8 paths"
        );
        if let Some(id) = org {
            ensure!(
                !id.is_empty()
                    && !id.starts_with('-')
                    && !id.contains(|c: char| c.is_control() || c.is_whitespace()),
                "Invalid organization for the Zoo review"
            );
        }
        Ok(Self {
            cli,
            config,
            org: org.map(str::to_owned),
        })
    }

    fn bind(&self, cmd: &mut Command) {
        cmd.arg("--zoo-cli")
            .arg(&self.cli)
            .arg("--zoo-config")
            .arg(&self.config);
        if let Some(org) = &self.org {
            cmd.arg("--zoo-org").arg(org);
        }
    }
}

fn stage_command(bin: &Path, args: &PublishArgs, review: Option<&ZooReview>) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(["hf-release", "stage-hf", "--repo", &args.repo, "--dir"])
        .arg(&args.dir)
        .arg("--paired-dir")
        .arg(&args.paired_dir)
        .args([
            "--variant",
            &args.variant,
            "--format",
            &args.format,
            "--profile",
        ])
        .arg(&args.profile);
    if let Some(third) = &args.third_dir {
        cmd.arg("--third-dir").arg(third);
    }
    if let Some((review, id)) = review
        .zip(args.zoo_model.as_deref())
        .filter(|(_, id)| args.confirm_publish && !args.dry_run && release_model(id).is_ok())
    {
        cmd.args(["--zoo-model", id]);
        review.bind(&mut cmd);
        cmd.arg("--confirm-publish");
    } else {
        cmd.args(["--dry-run", "--skip-hf"]);
    }
    cmd
}

fn stage(
    bin: &Path,
    args: &PublishArgs,
    request: &Request,
    approval: Option<(&Receipt, &ZooReview)>,
) -> Result<Receipt> {
    ensure!(
        approval.is_none() || (args.confirm_publish && !args.dry_run),
        "Explicit publication confirmation required"
    );
    let output = stage_command(bin, args, approval.map(|(_, review)| review))
        .output()
        .context("Cannot run hanzo-packager")?;
    ensure!(output.status.success(), "Qualification refused. Check all inventories, the profile, gate receipts and privacy audit locally.");
    let receipt: Receipt = serde_json::from_slice(&output.stdout)
        .map_err(|_| anyhow!("Expected a paired stage-hf receipt from hanzo-packager"))?;
    receipt.check(args, request, approval.map(|(prior, _)| prior))?;
    Ok(receipt)
}

pub fn run(mut args: PublishArgs, config: &Path, org: Option<&str>) -> Result<()> {
    prepare(&mut args)?;
    let review = args
        .confirm_publish
        .then(|| ZooReview::resolve(config, org))
        .transpose()?;
    let request = Request::read(&args)?;
    let bin = match std::env::var_os(PACKAGER_ENV) {
        Some(path) => PathBuf::from(path),
        None => launch::resolve_sibling(PACKAGER_ENV, &["hanzo-packager"])
            .context("Install hanzo-packager with paired verification support")?,
    };
    let bin = bin
        .canonicalize()
        .context("Cannot resolve hanzo-packager")?;
    ensure!(bin.is_file(), "Expected a hanzo-packager executable");
    let identity = packager_digest(&bin)?;
    check_packager(&bin, args.third_dir.is_some(), args.confirm_publish)?;
    let local = stage(&bin, &args, &request, None)?;
    ensure!(
        identity == packager_digest(&bin)? && request == Request::read(&args)?,
        "The packager or release inputs changed during preflight. No publication attempted."
    );
    let result = if let Some(review) = review {
        // A failed readback may follow a successful remote commit. Never fall
        // back to another uploader, retry, or echo potentially private logs.
        let receipt = stage(&bin, &args, &request, Some((&local, &review)))
            .map_err(|_| anyhow!(RECONCILE))?;
        ensure!(
            packager_digest(&bin).is_ok_and(|d| d == identity)
                && Request::read(&args).is_ok_and(|r| r == request),
            RECONCILE
        );
        receipt
    } else {
        local
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        let GateEvidence {
            primary,
            paired,
            third,
        } = &result.gate_evidence;
        print!("{} {}", result.status, result.repo_id);
        for item in [primary, paired].into_iter().chain(third.iter()) {
            print!("  {} {}/{}", item.format, item.passed, item.required);
        }
        println!();
        if let Some(revision) = result.after_sha {
            println!("Verified Hub revision {revision}");
        } else {
            println!("Local checks only. No Hub authorization, write or readback.");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
