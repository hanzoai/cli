//! Local `AGENTS.md` instruction digest & cross-machine sync (`hanzo devices link instructions`).
//!
//! Linked machines include `instructionsHash` (SHA-256 of `~/.hanzo/dev/AGENTS.md`,
//! honoring `HANZO_DEV_HOME`, `DEV_HOME`, and `HOME`) in their registration and
//! heartbeat payloads. These subcommands let operators inspect, export, diff, and
//! atomically apply instructions across machines.

use super::network::TargetSummary;
use super::{Caller, Signer};
use crate::config::Config;
use anyhow::{anyhow, bail, Context, Result};
use colored::*;
use hanzo_gen::Root;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

/// `hanzo devices link instructions <hash|export|diff|apply>`.
#[derive(clap::Subcommand, Debug, Clone)]
pub enum InstructionsCommands {
    /// Print the SHA-256 hash of local `~/.hanzo/dev/AGENTS.md`
    Hash {
        /// Output JSON (`path`, `exists`, `instructionsHash`, `bytes`)
        #[arg(long)]
        json: bool,
    },
    /// Export local `~/.hanzo/dev/AGENTS.md` to stdout or a file
    Export {
        /// Write to FILE instead of stdout
        #[arg(short = 'o', long = "output", value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Diff local `AGENTS.md` against another file/stdin, or compare hashes across linked machines
    Diff {
        /// Path to another `AGENTS.md` (`-` reads stdin). Omit on a terminal to compare linked machines
        file: Option<PathBuf>,
        /// Exit non-zero if local and target instructions differ
        #[arg(long)]
        check: bool,
        #[command(flatten)]
        signer: Signer,
    },
    /// Atomically replace local `~/.hanzo/dev/AGENTS.md` from a file or stdin
    Apply {
        /// Source file (`-` or omitted reads stdin)
        file: Option<PathBuf>,
        /// Verify the incoming content's SHA-256 matches this digest before writing
        #[arg(long, value_name = "SHA256")]
        expected_hash: Option<String>,
    },
}

/// Resolve this machine's `AGENTS.md` path:
/// `$HANZO_DEV_HOME/AGENTS.md` > `$DEV_HOME/AGENTS.md` > `<HOME>/.hanzo/dev/AGENTS.md`.
pub fn resolve_path(root: &Root) -> PathBuf {
    resolve_path_with(root, |k| std::env::var_os(k))
}

pub(crate) fn resolve_path_with(root: &Root, var: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    let dir = var("HANZO_DEV_HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| var("DEV_HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| root.hanzo().join("dev"));
    dir.join("AGENTS.md")
}

/// Lowercase 64-character hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Compute the local `AGENTS.md` SHA-256 digest if the file exists.
pub fn local_hash(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(sha256_hex(&bytes))
}

/// Short 12-char digest prefix for human tables.
pub fn short_hash(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

/// Atomically write `bytes` to `dest` via sibling temp file + rename.
pub fn atomic_write(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", dest.display()))?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("AGENTS.md");
    let staged = parent.join(format!(
        ".{name}.tmp.{}.{:08x}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let write_res = (|| -> Result<()> {
        let mut f = std::fs::File::create(&staged)
            .with_context(|| format!("creating {}", staged.display()))?;
        f.write_all(bytes)
            .with_context(|| format!("writing {}", staged.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing {}", staged.display()))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&staged, dest) {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("installing {}", dest.display()));
    }
    Ok(())
}

/// Render the `instructions` section lines for `hanzo devices link status`.
pub(crate) fn status_lines(
    local_path: &Path,
    local_digest: Option<&str>,
    targets: Option<&[TargetSummary]>,
) -> Vec<String> {
    let mut lines = Vec::new();
    match local_digest {
        Some(h) => lines.push(format!("  local  sha256:{h}  ({})", local_path.display())),
        None => lines.push(format!("  local  not found ({})", local_path.display())),
    }
    if let Some(targets) = targets {
        for t in targets {
            let name = if !t.host.is_empty() {
                t.host.as_str()
            } else if !t.label.is_empty() {
                t.label.as_str()
            } else {
                t.id.as_str()
            };
            match (t.instructions_hash.as_deref(), local_digest) {
                (Some(remote), Some(local)) if remote == local => {
                    lines.push(format!("  {name}  sha256:{}  in sync", short_hash(remote)));
                }
                (Some(remote), Some(_)) => {
                    lines.push(format!("  {name}  sha256:{}  differs", short_hash(remote)));
                }
                (Some(remote), None) => {
                    lines.push(format!("  {name}  sha256:{}", short_hash(remote)));
                }
                (None, _) => {
                    lines.push(format!("  {name}  not reported"));
                }
            }
        }
    }
    lines
}

/// Dispatch `hanzo devices link instructions <subcommand>`.
pub async fn run(cfg: &mut Config, cmd: InstructionsCommands) -> Result<()> {
    let root = Root::need()?;
    let path = resolve_path(&root);
    match cmd {
        InstructionsCommands::Hash { json: as_json } => cmd_hash(&path, as_json),
        InstructionsCommands::Export { output } => cmd_export(&path, output.as_deref()),
        InstructionsCommands::Diff {
            file,
            check,
            signer,
        } => cmd_diff(cfg, &path, file.as_deref(), check, &signer).await,
        InstructionsCommands::Apply {
            file,
            expected_hash,
        } => cmd_apply(&path, file.as_deref(), expected_hash.as_deref()),
    }
}

fn cmd_hash(path: &Path, as_json: bool) -> Result<()> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let digest = sha256_hex(&bytes);
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": path.display().to_string(),
                        "exists": true,
                        "instructionsHash": digest,
                        "bytes": bytes.len(),
                    }))?
                );
            } else {
                println!("{digest}");
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": path.display().to_string(),
                        "exists": false,
                        "instructionsHash": serde_json::Value::Null,
                        "bytes": 0,
                    }))?
                );
                Ok(())
            } else {
                bail!("no instructions file found at {}", path.display())
            }
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn cmd_export(path: &Path, output: Option<&Path>) -> Result<()> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading instructions file {}", path.display()))?;
    match output {
        Some(dest) if dest != Path::new("-") => {
            atomic_write(dest, &bytes)?;
            println!(
                "{} exported {} → {} (sha256:{})",
                "✓".green(),
                path.display(),
                dest.display(),
                short_hash(&sha256_hex(&bytes))
            );
        }
        _ => {
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(&bytes)
                .context("writing instructions to stdout")?;
            stdout.flush().context("flushing stdout")?;
        }
    }
    Ok(())
}

async fn cmd_diff(
    cfg: &mut Config,
    local_path: &Path,
    file: Option<&Path>,
    check: bool,
    signer: &Signer,
) -> Result<()> {
    let local_bytes = std::fs::read(local_path).ok();
    let local_digest = local_bytes.as_deref().map(sha256_hex);

    // If a file (or piped stdin) was provided, diff file contents directly.
    let compare_source = match file {
        Some(p) => Some(p.to_path_buf()),
        None if !std::io::stdin().is_terminal() => Some(PathBuf::from("-")),
        None => None,
    };

    if let Some(src) = compare_source {
        let (remote_label, remote_bytes) = read_source(&src)?;
        let remote_digest = sha256_hex(&remote_bytes);
        let local_raw = local_bytes.unwrap_or_default();
        let local_hash_str = local_digest.as_deref().unwrap_or("<missing>");
        if local_digest.as_deref() == Some(remote_digest.as_str()) {
            println!("{} in sync (sha256:{remote_digest})", "✓".green());
            return Ok(());
        }
        println!(
            "local   sha256:{local_hash_str}  ({})",
            local_path.display()
        );
        println!("target  sha256:{remote_digest}  ({remote_label})");
        let local_text = String::from_utf8_lossy(&local_raw);
        let remote_text = String::from_utf8_lossy(&remote_bytes);
        let patch = line_diff(
            &local_path.display().to_string(),
            &local_text,
            &remote_label,
            &remote_text,
        );
        print!("{patch}");
        if check {
            bail!("instructions differ (local {local_hash_str} != target {remote_digest})");
        }
        return Ok(());
    }

    // No file/pipe given on a terminal: compare local instructions hash across linked machines.
    let caller = Caller::sign_in(cfg, signer.token_command.as_deref()).await?;
    let targets = caller.targets().await?;
    println!("{}", "instructions".bold());
    for line in status_lines(local_path, local_digest.as_deref(), Some(&targets)) {
        println!("{line}");
    }
    let any_drift = local_digest.as_deref().is_some_and(|local| {
        targets
            .iter()
            .filter_map(|t| t.instructions_hash.as_deref())
            .any(|remote| remote != local)
    });
    if check && any_drift {
        bail!("instructions hash drift detected across linked machines");
    }
    Ok(())
}

fn cmd_apply(dest: &Path, file: Option<&Path>, expected_hash: Option<&str>) -> Result<()> {
    let src = file.unwrap_or_else(|| Path::new("-"));
    let (_, bytes) = read_source(src)?;
    let actual = sha256_hex(&bytes);
    if let Some(want) = expected_hash {
        let want_clean = want
            .trim()
            .trim_start_matches("sha256:")
            .to_ascii_lowercase();
        if actual != want_clean {
            bail!(
                "instructions hash mismatch: expected {want_clean}, got {actual} — refusing to apply"
            );
        }
    }
    atomic_write(dest, &bytes)?;
    println!(
        "{} applied {} (sha256:{actual}, {} bytes)",
        "✓".green(),
        dest.display().to_string().cyan(),
        bytes.len()
    );
    Ok(())
}

fn read_source(src: &Path) -> Result<(String, Vec<u8>)> {
    if src == Path::new("-") {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("reading instructions from stdin")?;
        Ok(("stdin".to_string(), buf))
    } else {
        let buf = std::fs::read(src).with_context(|| format!("reading {}", src.display()))?;
        Ok((src.display().to_string(), buf))
    }
}

/// Produce a clean line-by-line unified diff between `a` and `b` using LCS.
pub(crate) fn line_diff(label_a: &str, a: &str, label_b: &str, b: &str) -> String {
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    let (m, n) = (al.len(), bl.len());

    // Build LCS table backwards.
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if al[i] == bl[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = format!("--- {label_a}\n+++ {label_b}\n");
    let (mut i, mut j) = (0usize, 0usize);
    while i < m || j < n {
        if i < m && j < n && al[i] == bl[j] {
            out.push(' ');
            out.push_str(al[i]);
            out.push('\n');
            i += 1;
            j += 1;
        } else if j < n && (i == m || dp[i][j + 1] >= dp[i + 1][j]) {
            out.push('+');
            out.push_str(bl[j]);
            out.push('\n');
            j += 1;
        } else {
            out.push('-');
            out.push_str(al[i]);
            out.push('\n');
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_resolution_honors_hanzo_dev_home_dev_home_and_root() {
        let root = Root::at("/tmp/home-u");
        assert_eq!(
            resolve_path_with(&root, |_| None),
            PathBuf::from("/tmp/home-u/.hanzo/dev/AGENTS.md")
        );
        assert_eq!(
            resolve_path_with(&root, |k| (k == "DEV_HOME")
                .then(|| OsString::from("/opt/dev"))),
            PathBuf::from("/opt/dev/AGENTS.md")
        );
        assert_eq!(
            resolve_path_with(&root, |k| match k {
                "HANZO_DEV_HOME" => Some(OsString::from("/srv/hanzo-dev")),
                "DEV_HOME" => Some(OsString::from("/opt/dev")),
                _ => None,
            }),
            PathBuf::from("/srv/hanzo-dev/AGENTS.md")
        );
    }

    #[test]
    fn export_diff_and_apply_round_trip_with_expected_hash_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("box-a").join("AGENTS.md");
        let dst = tmp.path().join("box-b").join("AGENTS.md");
        let exported = tmp.path().join("bundle.md");

        let content_a = b"# Hanzo Rules\nLine one\nLine two\n";
        atomic_write(&src, content_a).unwrap();
        let hash_a = local_hash(&src).unwrap();
        assert_eq!(hash_a, sha256_hex(content_a));

        // Export to file.
        cmd_export(&src, Some(&exported)).unwrap();
        assert_eq!(std::fs::read(&exported).unwrap(), content_a);

        // Apply with wrong expected hash refuses and does not write dest.
        let err = cmd_apply(&dst, Some(&exported), Some(&"0".repeat(64)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("mismatch"), "{err}");
        assert!(!dst.exists());

        // Apply with matching sha256:<hash> writes atomically.
        cmd_apply(&dst, Some(&exported), Some(&format!("sha256:{hash_a}"))).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), content_a);
        assert_eq!(local_hash(&dst).as_deref(), Some(hash_a.as_str()));

        // Line diff highlights exact changes.
        let diff = line_diff("a", "one\ntwo\n", "b", "one\nthree\n");
        assert!(diff.contains("--- a\n+++ b\n"));
        assert!(diff.contains("-two\n"));
        assert!(diff.contains("+three\n"));
    }

    #[test]
    fn status_lines_compare_local_hash_against_linked_targets() {
        let local = sha256_hex(b"rules-v1");
        let other = sha256_hex(b"rules-v2");
        let targets = vec![
            TargetSummary {
                id: "tgt_1".into(),
                label: "spark".into(),
                host: "spark".into(),
                status: "online".into(),
                instructions_hash: Some(local.clone()),
            },
            TargetSummary {
                id: "tgt_2".into(),
                label: "halo".into(),
                host: "halo".into(),
                status: "online".into(),
                instructions_hash: Some(other.clone()),
            },
            TargetSummary {
                id: "tgt_3".into(),
                label: "old".into(),
                host: "old".into(),
                status: "online".into(),
                instructions_hash: None,
            },
        ];
        let lines = status_lines(
            Path::new("/h/.hanzo/dev/AGENTS.md"),
            Some(&local),
            Some(&targets),
        );
        assert!(lines[0].contains(&format!("sha256:{local}")), "{lines:?}");
        assert!(
            lines[1].contains("spark") && lines[1].contains("in sync"),
            "{lines:?}"
        );
        assert!(
            lines[2].contains("halo") && lines[2].contains("differs"),
            "{lines:?}"
        );
        assert!(
            lines[3].contains("old") && lines[3].contains("not reported"),
            "{lines:?}"
        );
    }
}
