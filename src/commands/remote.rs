//! `git-remote-zap`: git's helper for `zap://git.zt/<org>/<repo>` (gitremote-helpers(7),
//! `connect`).
//!
//! `git.upload` / `git.receive` (cloud `apps/git/duplex.go`, HIP-0114): an
//! `OpRequest (0x82)` carrying the repository and token, an `OpResponse (0x83)`, then
//! the pack protocol both ways in `StreamFrame (0x84)`s, over mTLS 1.3
//! (`ML-KEM-1024` + `ML-DSA-65`) through Hanzo ZT.

use std::io::{BufRead, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::commands::{auth, link};
use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::zap::{self, pq_tls};

/// The program name git looks for on `PATH` for `zap://` URLs.
pub const HELPER: &str = "git-remote-zap";
/// The one Factory host.
const HOST: &str = "git.zt";
/// The zone name its ZT service answers at.
const SERVICE: &str = "git.hanzo.zt";
/// Cloud's native ZAP listener.
const PORT: u16 = 9653;
/// The longest a stream lasts (cloud `sdk/plane/duplex.go`).
const LIMIT: Duration = Duration::from_secs(30 * 60);
const NO_BUNDLE: &str = "no Hanzo PQ mTLS bundle: set HANZO_PQ_TLS_DIR to tls.crt, tls.key, ca.crt";
const BASE: &str = "zap://git.zt/";
const INSTEAD: &str = "url.zap://git.zt/.insteadOf";
/// Factory URLs git rewrites to [`BASE`].
const PREFIXES: [&str; 4] = [
    "git@git.zt:",
    "git@git.hanzo.ai:",
    "https://git.hanzo.ai/",
    "https://factory.hanzo.ai/",
];
const STREAM: &str = "1";
const CHUNK: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

/// `git-remote-zap <remote> <url>`; returns the exit status.
pub async fn run(args: &[String]) -> i32 {
    match serve(args).await {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "{HELPER}: {e:#}");
            128
        }
    }
}

async fn serve(args: &[String]) -> Result<()> {
    let url = args
        .get(1)
        .or_else(|| args.first())
        .ok_or_else(|| anyhow!("usage: {HELPER} <remote> <url>"))?;
    let repo = repository(url)?;
    loop {
        // std's buffer is the one tokio's stdin drains, so nothing git sends is lost.
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut out = std::io::stdout();
        match line.trim_end() {
            "" => return Ok(()),
            "capabilities" => out.write_all(b"connect\n\n")?,
            command => {
                let op = match command.strip_prefix("connect ") {
                    Some("git-upload-pack") => "git.upload",
                    Some("git-receive-pack") => "git.receive",
                    _ => bail!("unsupported command `{command}`"),
                };
                let conn = open(&repo, op).await?;
                out.write_all(b"\n")?;
                out.flush()?;
                let stream = pump(conn, tokio::io::stdin(), tokio::io::stdout());
                return tokio::time::timeout(LIMIT, stream)
                    .await
                    .with_context(|| format!("{op}: no end from {HOST} in {LIMIT:?}"))?;
            }
        }
        out.flush()?;
    }
}

/// The repository a `zap://git.zt/` URL names. The URL carries no port.
fn repository(url: &str) -> Result<String> {
    let path = url
        .strip_prefix(BASE)
        .ok_or_else(|| anyhow!("refusing {url}: the Factory is {BASE}"))?
        .trim_matches('/');
    let repo = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = repo.split('/').collect();
    if !(2..=3).contains(&parts.len()) || parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
        bail!("expected {BASE}<org>[/<project>]/<repo>, got {url}");
    }
    Ok(repo.to_string())
}

/// The open's payload: each of `repo` and `token` behind its `u16` LE length.
fn payload(repo: &str, token: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(4 + repo.len() + token.len());
    for field in [repo, token] {
        let len = u16::try_from(field.len()).context("field too long")?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(field.as_bytes());
    }
    Ok(out)
}

/// Dial the Factory, send the op, and return the stream once it is accepted.
async fn open(
    repo: &str,
    op: &str,
) -> Result<impl AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    let mut bundle = pq_tls::discover_pq_tls_bundle().context(NO_BUNDLE)?;
    // The token goes only to a certificate naming the Factory, never the shared mesh name.
    bundle.server_name = SERVICE.to_string();
    let mut cfg = Config::load(None)?;
    let (_, token) = auth::bearer(&mut cfg, DEFAULT_BRAND).await?;
    let tcp = link::socks(SERVICE, PORT).await?;
    let mut conn = pq_tls::connect_pure_pq(tcp, &bundle, TIMEOUT).await?;

    let body = payload(repo, &token)?;
    let request = zap::encode_op(op, STREAM, zap::EDGE_FLAG_STREAMING, &[], &body);
    zap::write_frame(&mut conn, &request).await?;

    let reply = tokio::time::timeout(TIMEOUT, zap::read_frame(&mut conn))
        .await
        .with_context(|| format!("{op}: no answer from {HOST}"))??;
    let (status, _, payload) = zap::decode_op_response(&reply)?;
    if status != 200 {
        bail!("{op} {repo}: {status} {}", String::from_utf8_lossy(payload));
    }
    Ok(conn)
}

/// Carry `input` to the server and its frames to `output` until it ends the stream.
async fn pump<S, I, O>(conn: S, mut input: I, mut output: O) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let (mut read, mut write) = tokio::io::split(conn);
    let up = async {
        let mut buf = vec![0u8; CHUNK];
        for seq in 1u64.. {
            let n = input.read(&mut buf).await.context("reading from git")?;
            let flags = if n == 0 {
                zap::STREAM_FLAG_END
            } else {
                zap::STREAM_FLAG_DATA
            };
            let frame = zap::encode_stream_frame(STREAM, seq, flags, &buf[..n]);
            // A server that has closed says why on the read side.
            if zap::write_frame(&mut write, &frame).await.is_err() || n == 0 {
                break;
            }
        }
        std::future::pending::<Result<()>>().await
    };
    let down = async {
        loop {
            let frame = zap::read_frame(&mut read)
                .await
                .context("the Factory closed the stream early")?;
            let (flags, data) = zap::decode_stream_frame(&frame)?;
            if flags & zap::STREAM_FLAG_CANCEL != 0 {
                bail!("the Factory aborted the stream");
            }
            if !data.is_empty() {
                output.write_all(data).await?;
                output.flush().await?;
            }
            if flags & zap::STREAM_FLAG_END != 0 {
                return Ok::<(), anyhow::Error>(());
            }
        }
    };
    tokio::select! {
        r = down => r,
        r = up => r,
    }
}

fn config(home: &Path, args: &[&str]) -> Result<(bool, String)> {
    let out = Command::new("git")
        .args(["config", "--file"])
        .arg(home.join(".gitconfig"))
        .args(args)
        .output()
        .context("running git config")?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// Whether `core.sshCommand` still names the removed `git-ssh`.
fn stale(home: &Path) -> bool {
    config(home, &["--get", "core.sshCommand"]).is_ok_and(|(ok, v)| ok && v.contains("git-ssh"))
}

fn missing(home: &Path) -> Vec<&'static str> {
    let have = config(home, &["--get-all", INSTEAD])
        .map(|(_, v)| v)
        .unwrap_or_default();
    PREFIXES
        .into_iter()
        .filter(|p| !have.lines().any(|l| l == *p))
        .collect()
}

/// Whether git in `home` reaches the Factory over ZAP.
pub(crate) fn configured(home: &Path) -> bool {
    missing(home).is_empty()
        && !stale(home)
        && hanzo_gen::exe::find(HELPER).is_some()
        && pq_tls::discover_pq_tls_bundle().is_some()
}

/// Put [`HELPER`] beside `hanzo` and point git's Factory URLs at [`BASE`].
pub(crate) fn configure(home: &Path) -> Result<()> {
    install()?;
    rewrite(home, pq_tls::discover_pq_tls_bundle().is_some())
}

/// Drop `git-ssh`, then add the rewrites. Without a bundle the helper cannot
/// connect, so Factory URLs stay as they are.
fn rewrite(home: &Path, bundle: bool) -> Result<()> {
    if stale(home) && !config(home, &["--unset-all", "core.sshCommand"])?.0 {
        bail!("git config could not unset core.sshCommand");
    }
    if !bundle {
        bail!(NO_BUNDLE);
    }
    for prefix in missing(home) {
        if !config(home, &["--add", INSTEAD, prefix])?.0 {
            bail!("git config could not add {INSTEAD} {prefix}");
        }
    }
    Ok(())
}

/// Link [`HELPER`] to this binary beside the `hanzo` on `PATH` that is this binary,
/// else beside the binary itself.
fn install() -> Result<()> {
    let exe = std::env::current_exe().context("resolving our own binary")?;
    let real = exe.canonicalize()?;
    let beside = hanzo_gen::exe::find("hanzo")
        .filter(|p| p.canonicalize().ok().as_ref() == Some(&real))
        .unwrap_or_else(|| exe.clone());
    let dir: &Path = beside.parent().context("hanzo has no directory")?;
    let path = dir.join(format!("{HELPER}{}", std::env::consts::EXE_SUFFIX));
    if path.canonicalize().ok().as_ref() == Some(&real) {
        return Ok(());
    }
    let _ = std::fs::remove_file(&path);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&exe, &path);
    #[cfg(not(unix))]
    let made = std::fs::copy(&exe, &path).map(drop);
    made.with_context(|| format!("installing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_name_one_org_and_repo_on_the_factory() {
        assert_eq!(
            repository("zap://git.zt/hanzoai/cli.git").unwrap(),
            "hanzoai/cli"
        );
        assert_eq!(payload("a/b", "t").unwrap(), b"\x03\0a/b\x01\0t");
        for bad in [
            "zap://evil.example/a/b",
            "zap://git.zt:9999/a/b",
            "zap://git.zt/a",
            "zap://git.zt/a/b/c/d",
            "zap://git.zt/a/..",
            "https://git.zt/a/b",
        ] {
            assert!(repository(bad).is_err(), "{bad}");
        }
    }

    async fn served(frames: &[(u32, &[u8])]) -> (Result<()>, Vec<u8>) {
        let (client, mut server) = tokio::io::duplex(1 << 20);
        for (seq, (flags, data)) in frames.iter().enumerate() {
            let f = zap::encode_stream_frame(STREAM, seq as u64, *flags, data);
            zap::write_frame(&mut server, &f).await.unwrap();
        }
        let mut out = Vec::new();
        let r = pump(client, &b"0000"[..], &mut out).await;
        (r, out)
    }

    #[tokio::test]
    async fn pump_ends_on_end_and_fails_on_cancel_or_eof() {
        let (r, out) = served(&[
            (zap::STREAM_FLAG_DATA, b"000eversion 2\n"),
            (zap::STREAM_FLAG_END, b""),
        ])
        .await;
        r.unwrap();
        assert_eq!(out, b"000eversion 2\n");
        let end = zap::STREAM_FLAG_END | zap::STREAM_FLAG_CANCEL;
        let (r, _) = served(&[(end, b"")]).await;
        assert!(r.unwrap_err().to_string().contains("aborted"));
    }

    #[test]
    fn rewrite_replaces_git_ssh_only_with_a_bundle() {
        let home = tempfile::tempdir().unwrap();
        config(home.path(), &["core.sshCommand", "'hanzo' git-ssh"]).unwrap();
        assert!(stale(home.path()));
        assert!(rewrite(home.path(), false).is_err());
        assert!(!stale(home.path()));
        assert_eq!(missing(home.path()), PREFIXES);
        rewrite(home.path(), true).unwrap();
        assert!(missing(home.path()).is_empty());
    }
}
