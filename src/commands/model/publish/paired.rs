//! Delegate the release decision to hanzo-packager and check its local-only receipt.
use super::*;
use crate::commands::launch;
use anyhow::ensure;
use std::process::{Command, Stdio};

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

fn metadata(path: &Path) -> Result<Vec<u8>> {
    const MAX: u64 = 16 * 1024 * 1024;
    ensure!(
        path.symlink_metadata()?.is_file(),
        "Expected regular release metadata"
    );
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(MAX + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= MAX, "Release metadata too large");
    Ok(data)
}

#[derive(Deserialize, PartialEq, Eq)]
struct Stamp {
    schema_version: String,
    hash_algorithm: String,
    family: String,
    variant: String,
    format: String,
    artifact_sha256: String,
    canonical_base_sha256: String,
}

#[derive(PartialEq, Eq)]
struct Member {
    dir: PathBuf,
    stamp: Stamp,
    stamp_hash: String,
    inventory_hash: String,
    files: usize,
}

impl Member {
    fn read(path: &Path) -> Result<Self> {
        let dir = path.canonicalize()?;
        let raw = metadata(&dir.join("zen_release_manifest.json"))?;
        let stamp: Stamp =
            serde_json::from_slice(&raw).map_err(|_| anyhow!("Invalid release stamp"))?;
        ensure!(
            stamp.schema_version == "zen-release-manifest/v1"
                && stamp.hash_algorithm == "sha256-streaming-v2"
                && digest(&stamp.artifact_sha256)
                && digest(&stamp.canonical_base_sha256)
                && [&stamp.family, &stamp.variant, &stamp.format]
                    .iter()
                    .all(|s| s.starts_with(|c: char| c.is_ascii_alphanumeric())
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "Unsupported release stamp or identity"
        );
        let sums = metadata(&dir.join("SHA256SUMS"))?;
        let files = std::str::from_utf8(&sums)?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .count();
        ensure!(files > 0, "Empty checkpoint inventory");
        Ok(Self {
            dir,
            stamp,
            stamp_hash: sha256(&raw),
            inventory_hash: sha256(&sums),
            files,
        })
    }
}

#[derive(PartialEq, Eq)]
struct Request {
    profile: PathBuf,
    profile_hash: String,
    members: Vec<Member>,
}

impl Request {
    fn read(args: &PublishArgs) -> Result<Self> {
        ensure!(
            args.dry_run
                && !args.confirm_publish
                && !args.direct_hf
                && !args.allow_non_zenlm_org
                && args.checksums.is_none()
                && args.eval_report.is_none(),
            "Use --dry-run with the original local profiles and inventories only"
        );
        check_canonical_org(&args.repo, false)?;
        let profile = args
            .packager_config
            .as_ref()
            .context("--profile FILE is required")?
            .canonicalize()?;
        let raw = metadata(&profile)?;
        let policy: Value =
            serde_json::from_slice(&raw).map_err(|_| anyhow!("Invalid release profile"))?;
        ensure!(
            policy["schema_version"] == "hanzo-model-profile/v1"
                && matches!(
                    policy["publish_policy"].as_str(),
                    Some("public_hf" | "public_after_12gates")
                )
                && policy["gate"]["core_gates"]["privacy_mode"] == "public",
            "The shared profile holds this release or lacks an explicit public policy"
        );
        for section in ["gate", "packager"] {
            for key in ["name", "family", "publish_policy", "receipt_visibility"] {
                ensure!(
                    policy[section]
                        .get(key)
                        .is_none_or(|v| Some(v) == policy.get(key)),
                    "Conflicting release profile fields"
                );
            }
        }
        let partner = args
            .paired_dir
            .as_ref()
            .context("--paired-dir DIR is required")?;
        let members = [&args.dir, partner]
            .into_iter()
            .chain(&args.third_dir)
            .map(|dir| Member::read(dir))
            .collect::<Result<Vec<_>>>()?;
        let primary = &members[0].stamp;
        let mut formats = BTreeSet::new();
        let mut bases = BTreeSet::new();
        for m in &members {
            ensure!(
                m.stamp.family == primary.family
                    && m.stamp.variant == primary.variant
                    && formats.insert(&m.stamp.format)
                    && bases.insert(&m.stamp.canonical_base_sha256),
                "Expected distinct formats and checkpoints for the same release"
            );
        }
        // For Zen 7 the native checker uses its embedded destination policy.
        // An explicit restriction in the supplied profile must still be respected.
        let sku = if primary.family == "zen7" && primary.variant == "flagship" {
            "base"
        } else {
            &primary.variant
        };
        ensure!(
            policy["family"] == primary.family
                && policy["packager"]["hf_repos"]
                    .as_array()
                    .is_some_and(|repos| repos.iter().any(|r| r["repo_id"] == args.repo
                        && r["variant"] == sku
                        && r["format"] == primary.format)),
            "Profile does not authorize this exact family, variant, format and repository"
        );
        Ok(Self {
            profile,
            profile_hash: sha256(&raw),
            members,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    family: String,
    variant: String,
    format: String,
    artifact_sha256: String,
    canonical_base_sha256: String,
    gate_profile_sha256: String,
    inventory_sha256: String,
    verified_count: usize,
    passed: u32,
    required: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceSet {
    primary: Evidence,
    paired: Evidence,
    third: Option<Evidence>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    action: String,
    status: String,
    repo_id: String,
    variant: String,
    format: String,
    gate_evidence: EvidenceSet,
    uploaded: bool,
    public_release_allowed: bool,
    upload_files_count: usize,
}

fn validate(raw: &[u8], repo: &str, expected: &Request) -> Result<Value> {
    let receipt: Receipt =
        serde_json::from_slice(raw).map_err(|_| anyhow!("Unrecognized packager receipt"))?;
    let primary = &expected.members[0].stamp;
    let gates = &receipt.gate_evidence;
    ensure!(
        receipt.action == "stage-hf"
            && receipt.status == "LOCAL_PAIR_ONLY"
            && !receipt.uploaded
            && !receipt.public_release_allowed
            && receipt.upload_files_count > 0
            && receipt.repo_id == repo
            && receipt.variant == primary.variant
            && receipt.format == primary.format
            && gates.third.is_some() == (expected.members.len() == 3)
            && digest(&gates.primary.gate_profile_sha256),
        "Packager did not confirm an exact local-only review"
    );
    for (e, m) in [&gates.primary, &gates.paired]
        .into_iter()
        .chain(&gates.third)
        .zip(&expected.members)
    {
        ensure!(
            e.family == m.stamp.family
                && e.variant == m.stamp.variant
                && e.format == m.stamp.format
                && e.canonical_base_sha256 == m.stamp.canonical_base_sha256
                && e.artifact_sha256 == m.stamp.artifact_sha256
                && e.inventory_sha256 == m.inventory_hash
                && e.verified_count == m.files
                && e.gate_profile_sha256 == gates.primary.gate_profile_sha256
                && e.required >= REQUIRED_GATES_TOTAL
                && e.passed == e.required,
            "Packager evidence is incomplete or belongs to another checkpoint"
        );
    }
    Ok(json!({
        "scope": "local_paired_verification",
        "status": receipt.status,
        "verified_formats": expected.members.len(),
        "uploaded": false,
        "publication_allowed": false,
    }))
}

fn command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear().stdin(Stdio::null());
    cmd
}

fn local_command(
    bin: &Path,
    profile: &Path,
    dirs: (&Path, &Path, Option<&Path>),
    repo: &str,
    variant: &str,
    format: &str,
) -> Command {
    // --dry-run alone still contacts the Hub. Never forward arbitrary flags.
    let mut cmd = command(bin);
    cmd.args([
        "hf-release",
        "stage-hf",
        "--dry-run",
        "--skip-hf",
        "--no-science",
        "--profile",
    ])
    .arg(profile)
    .arg("--dir")
    .arg(dirs.0)
    .args([
        "--repo",
        repo,
        "--variant",
        variant,
        "--format",
        format,
        "--paired-dir",
    ])
    .arg(dirs.1);
    if let Some(third) = dirs.2 {
        cmd.arg("--third-dir").arg(third);
    }
    cmd
}

fn supports_pair(help: &[u8]) -> bool {
    let usage = String::from_utf8_lossy(help);
    [
        "hanzo-packager",
        "hf-release",
        "stage-hf",
        "--profile",
        "--paired-dir",
        "--third-dir",
        "--skip-hf",
        "--dry-run",
        "--zoo-model",
    ]
    .iter()
    .all(|s| usage.contains(s))
}

pub(super) fn verify(args: &PublishArgs) -> Result<Value> {
    let request = Request::read(args)?;
    let bin = launch::resolve_sibling(PACKAGER_ENV, PACKAGER_BINS)
        .context("Install the native hanzo-packager for local paired verification")?
        .canonicalize()?;
    let help = command(&bin).arg("--help").output()?;
    ensure!(
        help.status.success() && (supports_pair(&help.stderr) || supports_pair(&help.stdout)),
        "Upgrade hanzo-packager to the native paired release checker"
    );
    let primary = &request.members[0];
    let dirs = (
        primary.dir.as_path(),
        request.members[1].dir.as_path(),
        request.members.get(2).map(|m| m.dir.as_path()),
    );
    let output = local_command(
        &bin,
        &request.profile,
        dirs,
        &args.repo,
        &primary.stamp.variant,
        &primary.stamp.format,
    )
    .output()?;
    ensure!(
        output.status.success(),
        "Native paired verification failed. Check independent gate evidence locally"
    );
    ensure!(
        Request::read(args)? == request,
        "Release inputs changed during paired verification"
    );
    validate(&output.stdout, &args.repo, &request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Preview {
        #[command(flatten)]
        args: PublishArgs,
    }

    #[test]
    fn paired_checks_require_a_local_profile_and_dry_run() {
        let base = ["publish", "BF16", "--repo", "zenlm/zen7-35b-a3b"];
        let paired = [
            "--dry-run",
            "--profile",
            "hanzo.json",
            "--paired-dir",
            "MLX",
        ];
        let parse =
            |flags: &[&str]| Preview::try_parse_from(base.into_iter().chain(flags.iter().copied()));
        assert!(parse(&paired).is_ok());
        for missing in [
            &paired[1..],
            &["--dry-run", "--paired-dir", "MLX"],
            &["--third-dir", "NVFP4"],
        ] {
            assert!(parse(missing).is_err());
        }
        for conflict in [
            &["--confirm-publish"][..],
            &["--direct-hf"],
            &["--allow-non-zenlm-org"],
            &["--eval-report", "summary.json"],
            &["--checksums", "SHA256SUMS"],
        ] {
            assert!(parse(&[&paired[..], conflict].concat()).is_err());
        }
    }

    #[test]
    fn local_stage_never_requests_publication_or_remote_checks() {
        let third = Path::new("NVFP4");
        for extra in [None, Some(third)] {
            let cmd = local_command(
                Path::new("hanzo-packager"),
                Path::new("profile with spaces.json"),
                (Path::new("BF16"), Path::new("MLX"), extra),
                "zenlm/zen7-35b-a3b",
                "flagship",
                "bf16",
            );
            let mut expected = vec![
                "hf-release",
                "stage-hf",
                "--dry-run",
                "--skip-hf",
                "--no-science",
                "--profile",
                "profile with spaces.json",
                "--dir",
                "BF16",
                "--repo",
                "zenlm/zen7-35b-a3b",
                "--variant",
                "flagship",
                "--format",
                "bf16",
                "--paired-dir",
                "MLX",
            ];
            if extra.is_some() {
                expected.extend(["--third-dir", "NVFP4"]);
            }
            assert!(cmd.get_args().eq(expected));
        }
    }
}
