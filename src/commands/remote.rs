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
/// Cloud's canonical Pure-PQ ZAP listener (`:9999`).
const PORT: u16 = zap::DEFAULT_ZAP_PORT;
/// The longest a stream lasts (cloud `sdk/plane/duplex.go`).
const LIMIT: Duration = Duration::from_secs(30 * 60);
const NO_BUNDLE: &str = "no Hanzo PQ mTLS bundle: set HANZO_PQ_TLS_DIR to tls.crt, tls.key, ca.crt";
const BASE: &str = "zap://git.zt/";
const INSTEAD: &str = "url.zap://git.zt/.insteadOf";
/// Factory URLs git rewrites to [`BASE`].
const PREFIXES: [&str; 6] = [
    "git@git.zt:",
    "git@git.hanzo.zt:",
    "git@git.hanzo.ai:",
    "https://git.zt/",
    "https://git.hanzo.ai/",
    "https://factory.hanzo.ai/",
];

/// Standard Git verbs forwarded directly by `hanzo git <verb> ...` with
/// automatic transport detection (Pure-PQ `zap://git.zt`, SSH, or HTTPS) while
/// keeping Hanzo Factory API subcommands (`pulls`, `issues`, `repos`, `runs`,
/// `workflows`, `runners`, `activity`, `keys`, `link`, `list`, `org`, `pools`,
/// `usage`, `workspace`) untouched.
const GIT_VERBS: &[&str] = &[
    "add",
    "am",
    "apply",
    "archive",
    "bisect",
    "blame",
    "branch",
    "bundle",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "config",
    "describe",
    "diff",
    "fetch",
    "fsck",
    "gc",
    "grep",
    "init",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "merge",
    "mv",
    "notes",
    "pull",
    "push",
    "rebase",
    "reflog",
    "remote",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "rm",
    "shortlog",
    "show",
    "sparse-checkout",
    "stash",
    "status",
    "submodule",
    "switch",
    "tag",
    "worktree",
];

/// Whether `verb` is a standard Git CLI verb handled by `hanzo git <verb>`.
pub fn is_git_verb(verb: &str) -> bool {
    GIT_VERBS.contains(&verb)
}

/// Whether `url` targets the GitHub mirror (`github.com`).
fn is_github_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("git@github.com:")
        || lower.starts_with("https://github.com/")
        || lower.starts_with("http://github.com/")
        || lower.starts_with("ssh://git@github.com/")
        || lower.starts_with("ssh://github.com/")
        || lower.contains("@github.com:")
        || lower.contains("@github.com/")
}

/// Resolve the push destination URL for `git push [flags...] [remote] [refspec...]`.
fn push_target_url(args: &[String]) -> Option<String> {
    let mut remote: Option<&str> = None;
    let mut skip_next = false;
    for arg in args.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if matches!(
            arg.as_str(),
            "-o" | "--push-option" | "--receive-pack" | "--exec" | "--repo"
        ) {
            skip_next = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        remote = Some(arg.as_str());
        break;
    }
    if let Some(r) = remote {
        if r.contains("://") || r.contains(':') {
            return Some(r.to_string());
        }
        let out = Command::new("git")
            .args(["remote", "get-url", "--push", r])
            .output()
            .ok()?;
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        return None;
    }
    // No explicit remote: check current branch's configured remote, else `origin`.
    let default_remote = Command::new("git")
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|branch| {
            Command::new("git")
                .args(["config", "--get", &format!("branch.{branch}.remote")])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "origin".to_string());
    let out = Command::new("git")
        .args(["remote", "get-url", "--push", &default_remote])
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

/// Build the `git` argument list with automatic Factory URL rewriting (`zap://git.zt/`)
/// when a Pure-PQ mTLS bundle is available.
fn build_git_args(args: &[String], use_zap: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + if use_zap { PREFIXES.len() * 2 } else { 0 });
    if use_zap {
        for prefix in PREFIXES {
            out.push("-c".to_string());
            out.push(format!("{INSTEAD}={prefix}"));
        }
    }
    out.extend(args.iter().cloned());
    out
}

/// Run `hanzo git <git-verb> ...` with automatic transport detection:
/// - Refuses pushes to `github.com` fail-closed (Factory-only policy).
/// - Routes Factory SSH/HTTPS/`zap://` remotes over Pure-PQ `zap://git.zt` (`:9999`)
///   whenever a PQ mTLS bundle is present, ensuring `git-remote-zap` is on `PATH`.
/// - Passes non-Factory SSH/HTTPS remotes straight through to `git`.
pub fn run_git_passthrough(args: &[String]) -> Result<std::process::ExitCode> {
    if args.first().map(String::as_str) == Some("push") {
        if let Some(url) = push_target_url(args) {
            if is_github_url(&url) {
                bail!(
                    "refused push to `{url}` (Hanzo Factory is canonical; GitHub is a mirror — push to git@git.zt:<org>/<repo>.git or zap://git.zt/<org>/<repo>)"
                );
            }
        }
    }

    let use_zap = pq_tls::discover_pq_tls_bundle().is_some();
    let mut cmd = Command::new("git");
    if use_zap {
        let _ = install();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let mut paths = vec![dir.to_path_buf()];
                if let Some(existing) = std::env::var_os("PATH") {
                    paths.extend(std::env::split_paths(&existing));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
            }
        }
    }
    cmd.args(build_git_args(args, use_zap));
    let status = cmd.status().context("running git")?;
    let code = status.code().unwrap_or(1).clamp(0, 255) as u8;
    Ok(std::process::ExitCode::from(code))
}
const STREAM: &str = "1";
const CHUNK: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a stream may move no bytes either way. git's server sends keepalives
/// every 5s while it works (`uploadpack.keepAlive`, `receive.keepAlive`), so a
/// silence this long is a dead ZT circuit.
const IDLE: Duration = Duration::from_secs(60);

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
                let stream = pump(conn, tokio::io::stdin(), tokio::io::stdout(), IDLE);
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
/// Fails once no bytes move either way for `idle`.
async fn pump<S, I, O>(conn: S, mut input: I, mut output: O, idle: Duration) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let (mut read, mut write) = tokio::io::split(conn);
    let sent = std::sync::atomic::AtomicBool::new(false);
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
            sent.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        std::future::pending::<Result<()>>().await
    };
    let down = async {
        loop {
            // One read per frame, never cancelled: a dropped read would lose bytes.
            let next = zap::read_frame(&mut read);
            tokio::pin!(next);
            let frame = loop {
                tokio::select! {
                    r = &mut next => break r.context("the Factory closed the stream early")?,
                    _ = tokio::time::sleep(idle) => {
                        if !sent.swap(false, std::sync::atomic::Ordering::Relaxed) {
                            bail!("no bytes from {HOST} in {idle:?}: the ZT circuit is dead");
                        }
                    }
                }
            };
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
        let r = pump(client, &b"0000"[..], &mut out, IDLE).await;
        (r, out)
    }

    #[tokio::test]
    async fn pump_ends_a_silent_stream_after_idle() {
        // A circuit that accepted and then went dead: no frames, git waiting.
        let (client, _server) = tokio::io::duplex(1 << 16);
        let (_git, input) = tokio::io::duplex(1 << 16);
        let idle = Duration::from_millis(50);
        let started = std::time::Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            pump(client, input, tokio::io::sink(), idle),
        )
        .await
        .expect("pump hung on a dead circuit");
        assert!(r.unwrap_err().to_string().contains("circuit is dead"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn pump_outlives_idle_while_git_uploads() {
        // A push: the server is quiet while the pack goes up, then ends the stream.
        let (client, mut server) = tokio::io::duplex(1 << 20);
        let (mut git, input) = tokio::io::duplex(1 << 16);
        let idle = Duration::from_millis(60);
        tokio::spawn(async move {
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                git.write_all(b"pack").await.unwrap();
            }
            drop(git);
        });
        tokio::spawn(async move {
            let mut up = 0;
            loop {
                let f = zap::read_frame(&mut server).await.unwrap();
                let (flags, data) = zap::decode_stream_frame(&f).unwrap();
                up += data.len();
                if flags & zap::STREAM_FLAG_END != 0 {
                    break;
                }
            }
            assert_eq!(up, 32);
            let end = zap::encode_stream_frame(STREAM, 0, zap::STREAM_FLAG_END, b"");
            zap::write_frame(&mut server, &end).await.unwrap();
            std::future::pending::<()>().await
        });
        pump(client, input, tokio::io::sink(), idle).await.unwrap();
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

    #[test]
    fn port_is_canonical_9999_and_git_passthrough_detects_verbs_and_github_policy() {
        assert_eq!(PORT, 9999);
        for verb in ["push", "pull", "fetch", "clone", "status", "diff", "log", "tag"] {
            assert!(is_git_verb(verb), "expected git verb `{verb}`");
        }
        for api_cmd in ["pulls", "issues", "repos", "runs", "workflows", "activity", "list"] {
            assert!(!is_git_verb(api_cmd), "API subcommand `{api_cmd}` must not hijack");
        }
        for gh in [
            "git@github.com:hanzoai/cli.git",
            "https://github.com/hanzoai/cli.git",
            "ssh://git@github.com/hanzoai/cli.git",
        ] {
            assert!(is_github_url(gh), "expected github mirror refusal for `{gh}`");
        }
        for ok in [
            "git@git.zt:hanzoai/cli.git",
            "zap://git.zt/hanzoai/cli",
            "https://factory.hanzo.ai/hanzoai/cli.git",
        ] {
            assert!(!is_github_url(ok), "Factory URL `{ok}` must be allowed");
        }
        let args = vec!["push".to_string(), "origin".to_string(), "main".to_string()];
        let zap_args = build_git_args(&args, true);
        assert!(zap_args.contains(&"url.zap://git.zt/.insteadOf=https://factory.hanzo.ai/".to_string()));
        assert!(zap_args.contains(&"url.zap://git.zt/.insteadOf=git@git.zt:".to_string()));
        assert_eq!(build_git_args(&args, false), args);
    }
}
