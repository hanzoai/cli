//! Zero-Trust service hosting, dialing, supervision, and status (`hanzo link`).

use crate::config::Config;
use crate::iam::paths::DEFAULT_BRAND;
use crate::iam::store;
use anyhow::{anyhow, bail, Context, Result};
use colored::*;
use hanzo_gen::Root;
use serde::Serialize;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::{instructions, network, stopped, zt, Caller};

/// Who a tunnel, and the calls before it, sign in as.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct Signer {
    /// Sign in with what this command prints instead of your hanzo.ai session: a
    /// machine's own IAM client (e.g. /etc/hanzo/link/token). Run without a shell
    /// and split on spaces, as zt runs it
    #[arg(long, value_name = "CMD")]
    pub token_command: Option<String>,
}

impl Signer {
    /// The command the tunnel signs in with: the one given, else this binary's
    /// own `auth token` — the identity every other command here speaks as.
    pub(crate) fn tunnel_command(&self, cfg: &Config) -> Result<String> {
        if let Some(cmd) = &self.token_command {
            return Ok(cmd.clone());
        }
        let exe = std::env::current_exe().context("resolving our own binary")?;
        let exe = exe.to_str().context("this binary's path is not UTF-8")?;
        if exe.contains(char::is_whitespace) {
            bail!("{exe} has a space in it, and zt splits its token command on spaces: pass --token-command");
        }
        // `--as` rides along only when it names an identity held in that org;
        // otherwise the default signs in and the org stays a selection.
        Ok(match store::within(cfg, DEFAULT_BRAND).ok().flatten() {
            Some(id) => format!("{exe} --as {} auth token", id.owner),
            None => format!("{exe} auth token"),
        })
    }
}

/// `hanzo link ssh [MACHINE] [--port PORT] [-l USER]` — enable IAM-secured
/// `ssh.zt` automatically (or connect directly to a remote machine over Hanzo ZT).
#[allow(clippy::too_many_arguments)]
pub async fn connect_ssh(
    cfg: &mut Config,
    machine: Option<String>,
    port: u16,
    user: Option<String>,
    signer: Signer,
    args: Vec<String>,
) -> Result<()> {
    if let Some(target_machine) = machine {
        return crate::commands::ssh::run(
            cfg,
            target_machine,
            user,
            crate::commands::ssh::Via::Zt,
            signer,
            args,
        )
        .await;
    }
    let caller = Caller::sign_in(cfg, signer.token_command.as_deref()).await?;
    let target = format!("127.0.0.1:{port}");
    let label = Root::need()
        .ok()
        .map(|r| hanzo_gen::context::hostname(&r))
        .and_then(|h| crate::commands::ssh::machine_ssh_service_label(&h).ok())
        .unwrap_or_else(|| "ssh".to_string());
    let dns = self::publish(&caller, &label, &target).await?;
    println!("{} {} → {target}", "✓".green(), dns.cyan().bold());
    tunnel(cfg, &signer, zt::Mode::Host).await
}

const MANAGED_LINK_HEADER: &str = "# Managed by hanzo link";
const MANAGED_LINK_END: &str = "# End managed by hanzo link";
const LEGACY_MANAGED_GIT_HEADER: &str = "# Managed by `hanzo link git`";
const LEGACY_MANAGED_GIT_HEADER_PLAIN: &str = "# Managed by hanzo link git";

/// Whether a `~/.ssh/config` line is a `Host` line naming `git.zt`.
fn names_git_zt(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next().is_some_and(|w| w.eq_ignore_ascii_case("Host")) && words.any(|w| w == "git.zt")
}

fn is_legacy_git_header(line: &str) -> bool {
    matches!(
        line.trim(),
        LEGACY_MANAGED_GIT_HEADER | LEGACY_MANAGED_GIT_HEADER_PLAIN
    )
}

fn is_host_directive(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next().is_some_and(|w| w.eq_ignore_ascii_case("Host"))
}

fn is_managed_wildcard_zt(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next().is_some_and(|w| w.eq_ignore_ascii_case("Host"))
        && words.next() == Some("*.zt")
        && words.next().is_none()
}

fn quote_ssh_path(path: &str) -> String {
    format!("'{}'", path.replace('\'', r"'\''"))
}

fn render_managed_ssh_block(hanzo_bin: &str) -> String {
    let bin = quote_ssh_path(hanzo_bin);
    [
        MANAGED_LINK_HEADER.to_string(),
        "Host *.zt".to_string(),
        format!("  ProxyCommand {bin} link dial-stdio %h %p"),
        "  CheckHostIP no".to_string(),
        "  StrictHostKeyChecking accept-new".to_string(),
        MANAGED_LINK_END.to_string(),
    ]
    .join("\n")
}

fn managed_block_end(lines: &[&str], start: usize, unified: bool) -> usize {
    if unified {
        if let Some(rel) = lines[start + 1..]
            .iter()
            .position(|l| l.trim() == MANAGED_LINK_END)
        {
            return start + 1 + rel + 1;
        }
    }
    let mut seen_host = false;
    let mut i = start + 1;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            break;
        }
        if is_host_directive(trimmed) {
            let ours = names_git_zt(trimmed) || (unified && is_managed_wildcard_zt(trimmed));
            if !ours || (!unified && seen_host) {
                break;
            }
            seen_host = true;
        }
        i += 1;
    }
    i
}

/// Add or update the `# Managed by hanzo link` block: `Host *.zt` through
/// `hanzo link dial-stdio %h %p`. Replaces the older `git.zt` stanzas. Returns
/// `None` when already up to date.
pub(super) fn update_unified_ssh_config(existing: &str, hanzo_bin: &str) -> Option<String> {
    let block = render_managed_ssh_block(hanzo_bin);
    let lines: Vec<&str> = existing.lines().collect();
    let managed = lines
        .iter()
        .position(|l| l.trim() == MANAGED_LINK_HEADER)
        .map(|i| (i, true))
        .or_else(|| {
            lines
                .iter()
                .position(|l| is_legacy_git_header(l))
                .map(|i| (i, false))
        });
    if let Some((start, unified)) = managed {
        let end = managed_block_end(&lines, start, unified);
        let mut out: Vec<&str> = Vec::with_capacity(lines.len() + 12);
        out.extend_from_slice(&lines[..start]);
        out.extend(block.lines());
        out.extend_from_slice(&lines[end..]);
        let updated = format!("{}\n", out.join("\n"));
        return (updated != existing).then_some(updated);
    }
    if existing.trim().is_empty() {
        return Some(format!("{block}\n"));
    }
    let sep = if existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    Some(format!("{existing}{sep}{block}\n"))
}

/// Idempotently write the managed block to `~/.ssh/config`, so `ssh <machine>.zt`
/// works.
pub(crate) fn ensure_ssh_config() -> Result<()> {
    let Some(home) = dirs::home_dir() else {
        return Ok(());
    };
    let ssh_dir = home.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).context("creating ~/.ssh")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700));
    }
    let cfg_path = ssh_dir.join("config");
    let existing = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let hanzo_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_else(|| "hanzo".to_string());
    let Some(updated) = update_unified_ssh_config(&existing, &hanzo_bin) else {
        return Ok(());
    };
    std::fs::write(&cfg_path, updated).context("writing ~/.ssh/config")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Fast 50ms loopback TCP connect check for a local ZT listener.
pub(crate) fn loopback_port_ready(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_ok()
}

/// Fast 50ms loopback TCP connect check for the unified Hanzo ZT SOCKS5 listener.
pub(crate) fn unified_socks_ready(port: u16) -> bool {
    loopback_port_ready(port)
}

/// Handle to a background unified `zt` tunnel owned by `hanzo link`.
/// Kills the child process on drop so an ended link leaves no orphan tunnel.
pub(crate) struct UnifiedTunnel {
    child: Option<tokio::process::Child>,
    pub(crate) socks_port: Option<u16>,
    pub(crate) reused: bool,
}

impl Drop for UnifiedTunnel {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

/// Ensure `~/.ssh/config`, git's Factory URLs and ONE unified `zt` tunnel: `*.zt`
/// SOCKS5 (`127.0.0.1:1085`) and bound service hosting (unless `dial_only`).
/// Reuses an existing listener without spawning a duplicate.
pub(crate) async fn ensure_unified_tunnel(
    cfg: &Config,
    signer: &Signer,
    dial_only: bool,
) -> Result<UnifiedTunnel> {
    let socks_port = zt::DEFAULT_SOCKS_PORT;

    ensure_ssh_config()?;
    if let Some(home) = dirs::home_dir() {
        if let Err(e) = crate::commands::remote::configure(&home) {
            crate::warn(&format!("git is not set up for zap://git.zt/: {e:#}"));
        }
    }

    if unified_socks_ready(socks_port) {
        return Ok(UnifiedTunnel {
            child: None,
            socks_port: Some(socks_port),
            reused: true,
        });
    }

    let bin = zt::resolve_or_install().await?;
    let caps = zt::proxy_caps(&bin)?;
    if !caps.bind {
        bail!(
            "{} cannot keep its listener on this machine (no `tunnel proxy --bind`): upgrade zt",
            bin.display()
        );
    }
    let command = signer.tunnel_command(cfg)?;
    let active_socks = caps.socks.then_some(socks_port);
    let argv = zt::unified_args(&[], active_socks, dial_only, &command, caps);
    let child = tokio::process::Command::from(hanzo_gen::exe::command(&bin))
        .args(&argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting unified {}", bin.display()))?;
    Ok(UnifiedTunnel {
        child: Some(child),
        socks_port: active_socks,
        reused: false,
    })
}

fn socks_addr() -> String {
    std::env::var("HANZO_ZT_SOCKS_ADDR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("127.0.0.1:{}", zt::DEFAULT_SOCKS_PORT))
}

/// Encode an RFC 1928 SOCKS5 `CONNECT` request with `ATYP=0x03` (domain name).
pub(super) fn encode_socks5_connect(host: &str, port: u16) -> Result<Vec<u8>> {
    let host = host.trim();
    if host.is_empty() || host.len() > u8::MAX as usize {
        bail!("invalid SOCKS5 target host {host:?}: must be 1..=255 bytes");
    }
    let mut req = Vec::with_capacity(4 + 1 + host.len() + 2);
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host.len() as u8]);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    Ok(req)
}

pub(super) fn socks5_reply_error(rep: u8) -> &'static str {
    match rep {
        0x01 => "general SOCKS server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown SOCKS5 error",
    }
}

/// Read and validate an RFC 1928 SOCKS5 `CONNECT` reply, consuming all `BND.ADDR`
/// and `BND.PORT` bytes so subsequent stream bytes belong cleanly to the tunnel.
pub(super) async fn read_socks5_reply<R: AsyncRead + Unpin>(
    reader: &mut R,
    host: &str,
    port: u16,
) -> Result<()> {
    let mut hdr = [0u8; 4];
    reader
        .read_exact(&mut hdr)
        .await
        .context("reading SOCKS5 reply header")?;
    if hdr[0] != 0x05 {
        bail!("unexpected SOCKS5 reply version 0x{:02x}", hdr[0]);
    }
    if hdr[1] != 0x00 {
        bail!(
            "SOCKS5 CONNECT to {host}:{port} failed: {} (0x{:02x})",
            socks5_reply_error(hdr[1]),
            hdr[1]
        );
    }
    match hdr[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            reader
                .read_exact(&mut rest)
                .await
                .context("reading SOCKS5 IPv4 bind address")?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            reader
                .read_exact(&mut len)
                .await
                .context("reading SOCKS5 domain bind length")?;
            let mut rest = vec![0u8; len[0] as usize + 2];
            reader
                .read_exact(&mut rest)
                .await
                .context("reading SOCKS5 domain bind address")?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            reader
                .read_exact(&mut rest)
                .await
                .context("reading SOCKS5 IPv6 bind address")?;
        }
        atyp => bail!("unsupported SOCKS5 reply address type 0x{atyp:02x}"),
    }
    Ok(())
}

struct StdioStream {
    stdin: tokio::io::Stdin,
    stdout: tokio::io::Stdout,
}

impl AsyncRead for StdioStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_read(cx, buf)
    }
}

impl AsyncWrite for StdioStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdout).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_shutdown(cx)
    }
}

/// `HOST:PORT` through the unified Hanzo ZT SOCKS5 listener (`127.0.0.1:1085` or
/// `HANZO_ZT_SOCKS_ADDR`).
pub(crate) async fn socks(host: &str, port: u16) -> Result<tokio::net::TcpStream> {
    let connect_req = encode_socks5_connect(host, port)?;
    let addr = socks_addr();
    let mut stream = match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        _ => {
            bail!(
                "Hanzo Link ZT tunnel is not running on {addr} — run `hanzo link` or enable Hanzo Link in the menu bar"
            );
        }
    };
    let _ = stream.set_nodelay(true);

    tokio::time::timeout(Duration::from_secs(15), async {
        // RFC 1928 greeting: VER=5, NMETHODS=1, METHODS=[0x00 (no auth)].
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .context("writing SOCKS5 greeting")?;
        let mut method = [0u8; 2];
        stream
            .read_exact(&mut method)
            .await
            .context("reading SOCKS5 method selection")?;
        if method[0] != 0x05 {
            bail!("unexpected SOCKS5 version 0x{:02x}", method[0]);
        }
        if method[1] != 0x00 {
            bail!(
                "SOCKS5 proxy on {addr} rejected no-auth method (0x{:02x})",
                method[1]
            );
        }
        stream
            .write_all(&connect_req)
            .await
            .context("writing SOCKS5 CONNECT request")?;
        read_socks5_reply(&mut stream, host, port).await
    })
    .await
    .map_err(|_| anyhow!("timed out completing SOCKS5 handshake to {host}:{port} via {addr}"))??;
    Ok(stream)
}

/// Best-effort: when local `sshd` is listening on `127.0.0.1:<port>`, publish
/// `ssh-<machine>` on Hanzo ZT so `hanzo link` alone is enough for `hanzo ssh <machine>`
/// and `ssh <machine>.zt` without a separate `hanzo link ssh` step.
pub(crate) async fn ensure_machine_ssh_published(
    caller: &Caller,
    machine: &str,
    port: u16,
    quiet: bool,
) {
    if !loopback_port_ready(port) {
        return;
    }
    let Ok(label) = crate::commands::ssh::machine_ssh_service_label(machine) else {
        return;
    };
    let target = format!("127.0.0.1:{port}");
    match publish(caller, &label, &target).await {
        Ok(dns) if !quiet => println!("{} ssh {} → {target}", "→".green(), dns.cyan()),
        Ok(_) => {}
        Err(e) => tracing::debug!("skipping auto-publish of {label} ({e})"),
    }
}

/// Ordered ZT service hostnames `dial_stdio` tries for a given SSH target so
/// both platform-bound `ssh.<m>.hanzo` and `hanzo link`-published `ssh-<m>.hanzo.zt`
/// work seamlessly for `hanzo ssh evo`, `hanzo ssh evo.local`, and `ssh evo.zt`.
pub(super) fn dial_stdio_candidates(host: &str) -> Vec<String> {
    let trimmed = host.trim();
    let lower = trimmed.to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if let Some(m) = lower
        .strip_prefix("ssh.")
        .and_then(|rest| rest.strip_suffix(".hanzo"))
        .filter(|m| crate::commands::ssh::machine_name(m).is_ok() && !m.contains('.'))
    {
        push_unique(trimmed.to_string());
        push_unique(format!("ssh-{m}.hanzo.zt"));
        push_unique(format!("ssh-{m}.hanzo"));
        return out;
    }
    if let Some(m) = lower
        .strip_suffix(".local")
        .filter(|m| crate::commands::ssh::machine_name(m).is_ok() && !m.contains('.'))
    {
        push_unique(format!("ssh.{m}.hanzo"));
        push_unique(format!("ssh-{m}.hanzo.zt"));
        push_unique(format!("ssh-{m}.hanzo"));
        return out;
    }
    if let Some(m) = lower.strip_suffix(".zt").filter(|m| {
        !m.contains('.')
            && *m != "git"
            && *m != "factory"
            && !m.starts_with("ssh-")
            && crate::commands::ssh::machine_name(m).is_ok()
    }) {
        push_unique(trimmed.to_string());
        push_unique(format!("ssh.{m}.hanzo"));
        push_unique(format!("ssh-{m}.hanzo.zt"));
        push_unique(format!("ssh-{m}.hanzo"));
        return out;
    }
    push_unique(trimmed.to_string());
    out
}

/// `hanzo link dial-stdio <HOST> [PORT]` — proxy stdin/stdout to `HOST:PORT` over
/// Hanzo ZT (SSH `ProxyCommand`).
pub async fn dial_stdio(host: &str, port: u16) -> Result<()> {
    let candidates = dial_stdio_candidates(host);
    let mut last_err = None;
    let mut stream = None;
    for candidate in &candidates {
        match socks(candidate, port).await {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = match stream {
        Some(s) => s,
        None => {
            return Err(last_err.unwrap_or_else(|| anyhow!("no ZT target for {host}:{port}")));
        }
    };
    let mut stdio = StdioStream {
        stdin: tokio::io::stdin(),
        stdout: tokio::io::stdout(),
    };
    match tokio::io::copy_bidirectional(&mut stdio, &mut stream).await {
        Ok(_) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::NotConnected
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e).context("proxying stdio over Hanzo ZT SOCKS5"),
    }
}

/// `hanzo link host [NAME HOST:PORT]` — host this identity's services on the
/// network. With a name, publish it first and take its host role.
#[allow(dead_code)]
pub async fn host(
    cfg: &mut Config,
    publish: Option<(String, String)>,
    signer: Signer,
) -> Result<()> {
    if let Some((name, target)) = publish {
        let caller = Caller::sign_in(cfg, signer.token_command.as_deref()).await?;
        let dns = self::publish(&caller, &name, &target).await?;
        println!("{} {} → {target}", "✓".green(), dns.cyan().bold());
    }
    tunnel(cfg, &signer, zt::Mode::Host).await
}

/// Make sure the caller is on its org's network, unless the platform holds its
/// identity: those roles are universe's `link-fabric.sh` to set, and an org role
/// would put the identity in reach of a tenant steward's DELETE. `session` is the
/// caller's own, `None` when it has no identity on the fabric yet. Returns the
/// identity's name.
pub(super) async fn join(caller: &Caller, session: Option<&zt::Session>) -> Result<String> {
    if let Some(s) = session {
        let me = s.me().await?;
        if me.platform() {
            return Ok(format!("{} (the platform's)", me.name));
        }
    }
    Ok(caller.ensure(&[]).await?.name)
}

/// Put `name` on the caller's org network, forwarding to `target`, and make the
/// caller its host. Idempotent. Returns the name the fabric answers at.
pub async fn publish(caller: &Caller, name: &str, target: &str) -> Result<String> {
    let name = network::label(name)?;
    let (host, port) = network::host_port(target)?;
    if let Some(s) = zt::Session::open(&caller.token).await? {
        let me = s.me().await;
        s.close().await;
        let me = me?;
        // A platform ZT identity may only host what the fabric bound to it; it
        // may not publish arbitrary services. An explicit `--as <org>` is the
        // "publish as an org's identity" case this error names: the caller has
        // already chosen the tenant namespace for the service, so let the
        // fabric's own Bind check decide rather than refusing here.
        if me.platform() && caller.selected().is_none() {
            bail!(
                "{} is the platform's identity, and its roles are universe's link-fabric.sh to set: \
                 host what it is bound to with `hanzo link` alone, or publish under an org's identity with `--as <org>`",
                me.name
            );
        }
    }
    let fqn = format!("{name}.{}", caller.org);
    let dns = if caller.services().await?.iter().any(|s| s.service == fqn) {
        println!(
            "{} {fqn} is already published (`hanzo link rm {name}` first to point it elsewhere)",
            "·".dimmed()
        );
        format!("{fqn}.zt")
    } else {
        caller.publish(&name, &host, port).await?.dns
    };
    // The role names the service, and cloud refuses one for a service the org
    // does not have — so it is taken after the publish, never before.
    caller.ensure(&[format!("{name}-host")]).await?;
    Ok(dns)
}

/// `hanzo link dial SERVICE PORT` — carry local `PORT` to a service.
#[allow(dead_code)]
pub async fn dial(cfg: &mut Config, service: String, port: u16, signer: Signer) -> Result<()> {
    let caller = Caller::sign_in(cfg, signer.token_command.as_deref()).await?;
    let fqn = caller.scope(&service)?;
    // The org's own service admits the org's identities, so make sure this one is
    // among them. A service the org does not list is the platform's or another
    // org's: its own policy decides who dials it, and the identity is left alone.
    let listed = match caller.services().await {
        Ok(list) => list.iter().any(|s| s.service == fqn),
        Err(e) => {
            crate::warn(&format!(
                "could not read {}'s services ({e}); dialing {fqn} anyway",
                caller.org
            ));
            false
        }
    };
    let who = format!("{}/{}", caller.who.owner, caller.who.name);
    let mut session = zt::Session::open(&caller.token).await?;
    if listed {
        join(&caller, session.as_ref()).await?;
        if session.is_none() {
            session = zt::Session::open(&caller.token).await?;
        }
    }
    let session = session.ok_or_else(|| {
        anyhow!(
            "{who} has no identity on Hanzo ZT, and {fqn} is not {}'s to put it there",
            caller.org
        )
    })?;
    let bin = zt::resolve_or_install().await?;
    let caps = zt::proxy_caps(&bin)?;
    let checked = if caps.dial_only {
        Ok(())
    } else {
        session.dial_only(&who).await
    };
    session.close().await;
    checked?;
    tunnel(cfg, &signer, zt::Mode::Proxy { service: fqn, port }).await
}

/// Run a supervised `zt` tunnel in foreground (`hanzod` is the only background host daemon).
async fn tunnel(cfg: &Config, signer: &Signer, mode: zt::Mode) -> Result<()> {
    let bin = zt::resolve_or_install().await?;
    let command = signer.tunnel_command(cfg)?;
    let caps = match &mode {
        zt::Mode::Proxy { port, .. } => {
            let caps = zt::proxy_caps(&bin)?;
            if !caps.bind {
                bail!(
                    "{} cannot keep its listener on this machine (no `tunnel proxy --bind`): upgrade zt",
                    bin.display()
                );
            }
            println!(
                "{} listening on 127.0.0.1:{port} (zt's proxy mode)",
                "→".green()
            );
            caps
        }
        zt::Mode::Unified { .. } => {
            let caps = zt::proxy_caps(&bin)?;
            if !caps.bind {
                bail!(
                    "{} cannot keep its listener on this machine (no `tunnel proxy --bind`): upgrade zt",
                    bin.display()
                );
            }
            caps
        }
        zt::Mode::Host => zt::ProxyCaps::default(),
    };
    let guard = match &mode {
        zt::Mode::Host => Guard::Host(zt::Watch::new(&command)),
        zt::Mode::Proxy { port, .. } => Guard::Proxy(*port),
        zt::Mode::Unified { socks_port, .. } => match socks_port {
            Some(port) => Guard::Proxy(*port),
            None => Guard::Host(zt::Watch::new(&command)),
        },
    };
    let argv = match &mode {
        zt::Mode::Host => zt::args(&mode, &command),
        zt::Mode::Proxy { service, port } => zt::proxy_args(service, *port, &command, caps),
        zt::Mode::Unified {
            proxies,
            socks_port,
            dial_only,
        } => zt::unified_args(proxies, *socks_port, *dial_only, &command, caps),
    };
    supervise(&bin, &argv, guard).await
}

/// How long zt is given to come up before its guard starts asking.
const GRACE: Duration = Duration::from_secs(20);
/// How often a guard asks.
const POLL: Duration = Duration::from_secs(20);
/// The first wait before zt starts again, doubled per failure up to the last.
const BACKOFF: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));
/// A run this long was healthy, so the next failure starts the backoff over.
const STEADY: Duration = Duration::from_secs(300);

/// What a supervised tunnel watches beside zt's own exit.
///
/// zt does not always recover on its own: after a controller restart a host's
/// service refresh can fail mid-restart and never be retried, leaving it running
/// with no terminator, and a proxy closes its listener for good when its service
/// leaves view. Both look alive from outside, so each is asked about directly.
enum Guard {
    /// Every service this identity may host has a terminator on the fabric.
    Host(zt::Watch),
    /// The local port still listens.
    Proxy(u16),
}

impl Guard {
    /// Resolve with the reason to start zt again: after [`GRACE`], two failed
    /// checks in a row, [`POLL`] apart. A check that could not be made decides
    /// nothing.
    async fn lost(&mut self) -> String {
        tokio::time::sleep(GRACE).await;
        let mut misses = 0;
        loop {
            let finding = match self {
                Guard::Host(watch) => match watch.unhosted().await {
                    Ok(none) if none.is_empty() => Some(None),
                    Ok(bare) => Some(Some(format!("{} has no host on Hanzo ZT", bare.join(", ")))),
                    Err(e) => {
                        tracing::debug!("reading this identity's services: {e:#}");
                        None
                    }
                },
                Guard::Proxy(port) => {
                    listening(*port).map(|up| (!up).then(|| format!(":{port} stopped listening")))
                }
            };
            match finding {
                Some(Some(why)) => {
                    misses += 1;
                    if misses >= 2 {
                        return why;
                    }
                }
                Some(None) => misses = 0,
                None => {}
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

/// Run zt until the link is asked to stop, and start it again — with backoff —
/// whenever it exits or its guard finds it lost.
async fn supervise(bin: &std::path::Path, args: &[String], mut guard: Guard) -> Result<()> {
    let stop = stopped();
    tokio::pin!(stop);
    let mut backoff = BACKOFF.0;
    loop {
        let started = std::time::Instant::now();
        let mut child = tokio::process::Command::from(hanzo_gen::exe::command(bin))
            .args(args)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
        let why = tokio::select! {
            biased;
            _ = &mut stop => {
                let _ = child.kill().await;
                return Ok(());
            }
            status = child.wait() => match status {
                Ok(s) => format!("zt exited ({s})"),
                Err(e) => format!("zt could not be waited on ({e})"),
            },
            lost = guard.lost() => lost,
        };
        let _ = child.kill().await;
        if started.elapsed() >= STEADY {
            backoff = BACKOFF.0;
        }
        crate::warn(&format!(
            "{why}: starting zt again in {}s",
            backoff.as_secs()
        ));
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(BACKOFF.1);
    }
}

/// Whether something listens on `port`, from the kernel's own socket tables.
/// `None` where those cannot be read, which is every system but Linux.
fn listening(port: u16) -> Option<bool> {
    let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|t| std::fs::read_to_string(t).ok())
        .collect();
    if tables.is_empty() {
        return None;
    }
    Some(tables.iter().any(|t| listens_in(t, port)))
}

/// Whether a `/proc/net/tcp` table holds a LISTEN socket (state `0A`) on `port`.
pub(super) fn listens_in(table: &str, port: u16) -> bool {
    let want = format!("{port:04X}");
    table.lines().skip(1).any(|l| {
        let mut f = l.split_whitespace();
        let local = f.nth(1).unwrap_or_default();
        let state = f.nth(1).unwrap_or_default();
        state == "0A" && local.rsplit(':').next() == Some(want.as_str())
    })
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IdentityStatus {
    pub signed_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ServiceStatus {
    pub service: String,
    pub fqdn: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ServicesStatus {
    pub items: Vec<ServiceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TunnelStatus {
    pub pid: u32,
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listening: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BrowserProxyStatus {
    pub active: bool,
    pub bind: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct InstructionsStatus {
    pub local_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_digest: Option<String>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LinkStatusReport {
    pub identity: IdentityStatus,
    pub services: ServicesStatus,
    pub tunnels: Vec<TunnelStatus>,
    pub browser_proxy: BrowserProxyStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<InstructionsStatus>,
}

/// `hanzo link status` / `hanzo link ls` — this identity on the network,
/// active linked services and local ZT tunnels.
pub async fn status(cfg: &mut Config, signer: Signer, json: bool) -> Result<()> {
    let report = collect_status_with(cfg, &signer, true).await;
    if json {
        println!("{}", render_status_json(&report)?);
    } else {
        print!("{}", render_status_text(&report));
    }
    Ok(())
}

pub(super) async fn collect_status_with(
    cfg: &mut Config,
    signer: &Signer,
    include_cloud_and_local_procs: bool,
) -> LinkStatusReport {
    let caller = if include_cloud_and_local_procs {
        Caller::sign_in(cfg, signer.token_command.as_deref()).await
    } else {
        Err(anyhow!("offline status probe"))
    };

    let (identity, services, targets) = match &caller {
        Ok(caller) => {
            let mut id_status = IdentityStatus {
                signed_in: true,
                account: Some(format!("{}/{}", caller.who.owner, caller.who.name)),
                org: Some(caller.org.clone()),
                network_name: None,
                roles: Vec::new(),
                error: None,
            };
            match caller.identities().await {
                Ok(ids) => {
                    if let Some(i) = ids.iter().find(|i| i.external_id == caller.sub) {
                        id_status.network_name = Some(i.name.clone());
                        id_status.roles = i.roles.clone();
                    }
                }
                Err(e) => {
                    id_status.error = Some(e.to_string());
                }
            }
            let svc_status = match caller.services().await {
                Ok(list) => ServicesStatus {
                    items: list
                        .into_iter()
                        .map(|svc| ServiceStatus {
                            fqdn: format!("{}.zt", svc.service),
                            service: svc.service,
                        })
                        .collect(),
                    error: None,
                },
                Err(e) => ServicesStatus {
                    items: Vec::new(),
                    error: Some(e.to_string()),
                },
            };
            let targets = caller.targets().await.ok();
            (id_status, svc_status, targets)
        }
        Err(e) => (
            IdentityStatus {
                signed_in: false,
                account: None,
                org: None,
                network_name: None,
                roles: Vec::new(),
                error: Some(e.to_string()),
            },
            ServicesStatus {
                items: Vec::new(),
                error: Some("unavailable while signed out".to_string()),
            },
            None,
        ),
    };

    let tunnel_rows = if include_cloud_and_local_procs {
        let ps = hanzo_gen::exe::find("ps").and_then(|ps| {
            hanzo_gen::exe::command(ps)
                .args(["-eo", "pid=,args="])
                .output()
                .ok()
        });
        let running = ps
            .map(|o| tunnels(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
        running
            .into_iter()
            .map(|t| {
                let listening = t.port.map(|p| {
                    std::net::TcpStream::connect_timeout(
                        &([127, 0, 0, 1], p).into(),
                        Duration::from_millis(500),
                    )
                    .is_ok()
                });
                TunnelStatus {
                    pid: t.pid,
                    what: t.what,
                    port: t.port,
                    listening,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let proxy = if include_cloud_and_local_procs {
        super::browser::probe_status(super::browser::DEFAULT_BIND, super::browser::DEFAULT_PORT)
            .await
    } else {
        None
    };
    let proxy_line = super::browser::format_status_line(
        proxy.as_ref(),
        super::browser::DEFAULT_BIND,
        super::browser::DEFAULT_PORT,
    );
    let browser_proxy = BrowserProxyStatus {
        active: proxy.is_some(),
        bind: super::browser::DEFAULT_BIND.to_string(),
        port: super::browser::DEFAULT_PORT,
        mode: proxy.map(|p| p.mode),
        summary: proxy_line,
    };

    let instructions = if include_cloud_and_local_procs {
        Root::need().ok().map(|root| {
            let local_path = instructions::resolve_path(&root);
            let local_digest = instructions::local_hash(&local_path);
            let lines = instructions::status_lines(
                &local_path,
                local_digest.as_deref(),
                targets.as_deref(),
            );
            InstructionsStatus {
                local_path: local_path.display().to_string(),
                local_digest,
                lines,
            }
        })
    } else {
        None
    };

    LinkStatusReport {
        identity,
        services,
        tunnels: tunnel_rows,
        browser_proxy,
        instructions,
    }
}

pub(super) fn render_status_json(report: &LinkStatusReport) -> Result<String> {
    serde_json::to_string_pretty(report).context("serializing link status JSON")
}

pub(super) fn render_status_text(report: &LinkStatusReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    if report.identity.signed_in {
        let account = report.identity.account.as_deref().unwrap_or("unknown");
        let org = report.identity.org.as_deref().unwrap_or("unknown");
        let _ = writeln!(out, "{} {} in {}", "identity".bold(), account, org.cyan());
        if let Some(err) = &report.identity.error {
            let _ = writeln!(out, "  {} {err}", "unreadable:".red());
        } else if let Some(name) = &report.identity.network_name {
            let _ = writeln!(
                out,
                "  on {org}'s network as {} [{}]",
                name.cyan(),
                report.identity.roles.join(", ")
            );
        } else {
            let _ = writeln!(
                out,
                "  not in {org}'s list: `hanzo link` joins it (an identity the platform holds is never listed)"
            );
        }
    } else {
        let _ = writeln!(out, "{}", "identity".bold());
        let reason = report
            .identity
            .error
            .as_deref()
            .unwrap_or("not signed in (run `hanzo login`)");
        let _ = writeln!(out, "  {} {reason}", "unavailable:".yellow());
    }

    let _ = writeln!(out, "{}", "services".bold());
    if let Some(err) = &report.services.error {
        let _ = writeln!(out, "  {} {err}", "unreadable:".red());
    } else if report.services.items.is_empty() {
        let org = report.identity.org.as_deref().unwrap_or("this org");
        let _ = writeln!(out, "  none published by {org}");
    } else {
        for svc in &report.services.items {
            let _ = writeln!(out, "  {}  {}", svc.service.cyan(), svc.fqdn);
        }
    }

    let _ = writeln!(out, "{}", "tunnels".bold());
    if report.tunnels.is_empty() {
        let _ = writeln!(out, "  no zt tunnel is running here");
    } else {
        for t in &report.tunnels {
            let listening = match (t.port, t.listening) {
                (Some(p), Some(true)) => format!(" :{p} listening").green().to_string(),
                (Some(p), Some(false)) => format!(" :{p} not listening").red().to_string(),
                _ => String::new(),
            };
            let _ = writeln!(out, "  pid {}  {}{}", t.pid, t.what, listening);
        }
    }

    let _ = writeln!(out, "{}", "browser proxy".bold());
    if report.browser_proxy.active {
        let _ = writeln!(out, "  {}", report.browser_proxy.summary.green());
    } else {
        let _ = writeln!(out, "  {}", report.browser_proxy.summary.dimmed());
    }

    if let Some(instr) = &report.instructions {
        let _ = writeln!(out, "{}", "instructions".bold());
        for line in &instr.lines {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

/// A running `zt tunnel`, read off the process table.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Tunnel {
    pub(super) pid: u32,
    /// `host`, or `proxy k8s.hanzo:26443`.
    pub(super) what: String,
    /// The local port a proxy listens on.
    pub(super) port: Option<u16>,
}

/// Whether `arg` looks like a `zt tunnel proxy` `<service>:<port>` pair
/// (excluding URLs, flags, and loopback bind addresses like `127.0.0.1:1085`).
fn is_proxy_service_pair(arg: &str) -> bool {
    if arg.starts_with('-') || arg.contains("://") || arg.contains('/') {
        return false;
    }
    let Some((svc, port_str)) = arg.rsplit_once(':') else {
        return false;
    };
    if svc.is_empty()
        || svc.parse::<std::net::IpAddr>().is_ok()
        || (svc.starts_with('[') && svc.ends_with(']'))
    {
        return false;
    }
    if !svc
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return false;
    }
    port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

/// Every `zt tunnel …` in `ps -eo pid=,args=` output.
pub(super) fn tunnels(ps: &str) -> Vec<Tunnel> {
    ps.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let bin = words.next()?;
            let name = std::path::Path::new(bin).file_name()?.to_str()?;
            if !matches!(name, "zt" | "hanzo-zt" | "hanzozt") || words.next()? != "tunnel" {
                return None;
            }
            let mode = words.next()?;
            let mut pairs: Vec<&str> = Vec::new();
            let mut skip_next = false;
            for w in words {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if matches!(
                    w,
                    "--bind"
                        | "--socks"
                        | "--controller"
                        | "--token-command"
                        | "--config"
                        | "--as"
                        | "-c"
                ) {
                    skip_next = true;
                    continue;
                }
                if w.starts_with('-') {
                    continue;
                }
                if mode == "proxy" && is_proxy_service_pair(w) {
                    pairs.push(w);
                }
            }
            let port = pairs
                .first()
                .and_then(|p| p.rsplit(':').next()?.parse().ok());
            let what = std::iter::once(mode)
                .chain(pairs)
                .collect::<Vec<_>>()
                .join(" ");
            Some(Tunnel { pid, what, port })
        })
        .collect()
}

/// `hanzo link rm NAME` — take a published service off the org's network.
pub async fn rm(cfg: &mut Config, name: String, signer: Signer) -> Result<()> {
    let caller = Caller::sign_in(cfg, signer.token_command.as_deref()).await?;
    let fqn = caller.scope(&name)?;
    let svc = caller
        .services()
        .await?
        .into_iter()
        .find(|s| s.service == fqn)
        .ok_or_else(|| anyhow!("{fqn} is not published on {}'s network", caller.org))?;
    caller.unpublish(&svc.id).await?;
    println!("{} {fqn} is off {}'s network", "✓".green(), caller.org);
    Ok(())
}

#[cfg(test)]
mod ssh_dial_tests {
    use super::dial_stdio_candidates;

    #[test]
    fn dial_stdio_expands_platform_and_link_published_ssh_targets() {
        assert_eq!(
            dial_stdio_candidates("ssh.evo.hanzo"),
            vec!["ssh.evo.hanzo", "ssh-evo.hanzo.zt", "ssh-evo.hanzo"]
        );
        assert_eq!(
            dial_stdio_candidates("evo.local"),
            vec!["ssh.evo.hanzo", "ssh-evo.hanzo.zt", "ssh-evo.hanzo"]
        );
        assert_eq!(
            dial_stdio_candidates("evo.zt"),
            vec!["evo.zt", "ssh.evo.hanzo", "ssh-evo.hanzo.zt", "ssh-evo.hanzo"]
        );
        assert_eq!(dial_stdio_candidates("git.zt"), vec!["git.zt"]);
        assert_eq!(dial_stdio_candidates("ssh-evo.hanzo.zt"), vec!["ssh-evo.hanzo.zt"]);
    }
}
