//! `hanzo research` — the research ledger is the generated `/v1/research` tree;
//! this local command owns `queue`, the fleet job queue, and `artifacts get`,
//! which writes an artifact's bytes exactly. The collision law mounts every
//! other generated research operation beside them.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use sha2::{Digest, Sha256};

use crate::commands::product::{enc, Seam};
use crate::commands::queue::{self, QueueCommand};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;

#[derive(Args, Debug, Clone)]
pub struct ResearchArgs {
    #[command(subcommand)]
    pub command: ResearchCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ResearchCommand {
    /// Submit, list, inspect and cancel fleet jobs, and see which workers are online
    Queue {
        #[command(subcommand)]
        command: QueueCommand,
    },
    /// Recorded research artifacts
    Artifacts {
        #[command(subcommand)]
        command: ArtifactsCommand,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ArtifactsCommand {
    /// Write one recorded artifact's bytes, exactly, to stdout or a file (`GET /v1/research/artifacts/{sha256}`)
    Get {
        /// Content hash, `sha256:<hex>` or bare hex
        sha256: String,
        /// Write to this file instead of stdout
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
}

/// The 64 lowercase hex digits of a `sha256:<hex>` or bare hash.
fn digest_of(raw: &str) -> Result<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("expected a sha256 as 64 hex digits, optionally prefixed `sha256:` (got {raw:?})");
    }
    Ok(hex.to_ascii_lowercase())
}

/// The most of an error body worth showing.
const CLIP: usize = 300;

/// An error body as one trimmed line of text, cut at `CLIP` bytes on a character edge.
fn clip(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.len() <= CLIP {
        return text.to_string();
    }
    let mut end = CLIP;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... ({} bytes)", &text[..end], text.len())
}

/// Write `bytes` to `path` whole or not at all: a temp file beside it, synced, then
/// renamed over the target. A symlink at `path` is refused, never written through.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing to write through the symlink {}", path.display());
        }
        if meta.is_dir() {
            bail!("{} is a directory", path.display());
        }
    }
    let name = path
        .file_name()
        .with_context(|| format!("{} names no file", path.display()))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => std::path::Path::new("."),
    };
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = dir.join(tmp_name);
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("failed to write {}", path.display()));
    }
    Ok(())
}

/// The artifact's bytes, checked against the hash that named them.
pub async fn fetch_artifact(seam: &Seam, sha256: &str) -> Result<Vec<u8>> {
    let want = digest_of(sha256)?;
    let (status, bytes) = seam
        .fetch_bytes(&format!("/v1/research/artifacts/{}", enc(&want)))
        .await?;
    if status == 401 {
        bail!(
            "artifact {want}: {}",
            crate::commands::product::SIGNED_OUT_HINT
        );
    }
    if !(200..300).contains(&status) {
        bail!("artifact {want} failed ({status}): {}", clip(&bytes));
    }
    let got: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != want {
        bail!("artifact bytes hash to {got}, not the {want} that was asked for");
    }
    Ok(bytes)
}

pub async fn run(cfg: &mut Config, args: ResearchArgs) -> Result<()> {
    let seam = Seam::open_with_token_fallback(cfg, DEFAULT_BRAND).await?;
    match args.command {
        ResearchCommand::Queue { command } => queue::run(&seam, command).await,
        ResearchCommand::Artifacts {
            command: ArtifactsCommand::Get { sha256, out },
        } => {
            let bytes = fetch_artifact(&seam, &sha256).await?;
            match out {
                Some(path) => write_atomic(&path, &bytes),
                None => {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&bytes)?;
                    stdout.flush()?;
                    Ok(())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve(body: Vec<u8>, status: u16) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });
        base
    }

    fn sha(b: &[u8]) -> String {
        Sha256::digest(b)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    }

    #[tokio::test]
    async fn the_bytes_read_back_hash_to_the_requested_sha256() {
        // Not UTF-8, not newline-terminated, and 5,008 bytes like the upload that read back as 5,009.
        let body: Vec<u8> = (0..5008u32).map(|i| (i * 7 % 256) as u8).collect();
        let base = serve(body.clone(), 200).await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let got = fetch_artifact(&seam, &format!("sha256:{}", sha(&body)))
            .await
            .unwrap();
        assert_eq!(got.len(), 5008);
        assert_eq!(sha(&got), sha(&body));
    }

    #[tokio::test]
    async fn bytes_that_do_not_match_the_hash_are_refused() {
        let base = serve(b"other".to_vec(), 200).await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let err = fetch_artifact(&seam, &sha(b"wanted")).await.unwrap_err();
        assert!(err.to_string().contains("not the"), "{err}");
        let base = serve(b"missing".to_vec(), 404).await;
        let seam = Seam::for_http_test(&base, "tok", None);
        assert!(fetch_artifact(&seam, &sha(b"x"))
            .await
            .unwrap_err()
            .to_string()
            .contains("404"));
    }

    #[test]
    fn the_hash_must_be_64_hex_digits() {
        let h = sha(b"x");
        assert_eq!(digest_of(&format!("sha256:{h}")).unwrap(), h);
        assert_eq!(digest_of(&h.to_uppercase()).unwrap(), h);
        assert!(digest_of("sha256:abc").is_err());
        assert!(digest_of("../etc/passwd").is_err());
    }

    #[test]
    fn out_replaces_the_file_whole_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("art-out-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("a.bin");
        std::fs::write(&out, b"old contents that are longer").unwrap();
        write_atomic(&out, b"\x00new").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"\x00new");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(names.len(), 1, "no temp file may remain");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn out_refuses_to_write_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("art-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("victim");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.join("out");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_atomic(&link, b"x").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn error_bodies_are_clipped_on_a_character_edge() {
        let body = "é".repeat(500);
        let said = clip(body.as_bytes());
        assert!(said.len() < 340 && said.contains("1000 bytes"));
        assert_eq!(clip(b"  short \n"), "short");
    }

    #[tokio::test]
    async fn a_401_names_the_sign_in_and_a_long_error_body_is_clipped() {
        let base = serve(b"nope".to_vec(), 401).await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let e = fetch_artifact(&seam, &"a".repeat(64)).await.unwrap_err();
        assert!(format!("{e}").contains("hanzo auth login"), "{e}");
        let base = serve(vec![b'x'; 5000], 500).await;
        let seam = Seam::for_http_test(&base, "tok", None);
        let e = format!(
            "{:#}",
            fetch_artifact(&seam, &"a".repeat(64)).await.unwrap_err()
        );
        assert!(e.len() < 450, "{}", e.len());
    }
}
