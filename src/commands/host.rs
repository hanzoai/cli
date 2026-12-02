//! `hanzo host` — the LOCAL cloud, so every cloud command works with no server.
//!
//! Every cloud call resolves WHERE through [`origin`]. When the active network
//! points at loopback, that resolution also GUARANTEES something is listening
//! there: it reuses a running host, or starts the one `make host` built in a
//! hanzoai/cloud checkout. Nothing links Go.
//!
//! WHY the host and not the 108 app binaries: the host is a ROUTER that mounts
//! each subsystem as its own process, started on the first request that reaches
//! its prefix. Cold is ~15ms, warm ~0.5ms, and an app nobody calls costs a route
//! entry. So pointing the CLI at the host gets the whole surface for the price of
//! the commands actually run.
//!
//! WHY a persistent daemon rather than a child per command: that laziness only
//! pays off warm. Stopping the host between commands would make every call cold
//! and throw the entire benefit away. It outlives the CLI, and `hanzo host stop`
//! ends it — SIGTERM, which zip drains LIFO into every child it started.
//!
//! WHY a unix socket, and WHY ZAP: the host serves the SAME routes on two wires —
//! ZAP, the fleet's primary transport, and HTTP, a secondary view for third
//! parties who cannot speak it. The CLI is first party, so locally it speaks ZAP
//! ([`crate::zap`]) over a unix socket in the user's own state directory: no
//! HTTP grammar, no second serialization, no port on any interface. The host is
//! still told to bind loopback TCP because `cmd/host` always listens on both, but
//! nothing here dials it — a bound port is never what "running" means to us.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use colored::*;
use hanzo_client::Method;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::commands::network;
use crate::config::Config;

/// How long a freshly started host gets to answer `/healthz`. It boots its eager
/// subsystems first, so this is seconds, not milliseconds.
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait on a single `/healthz` probe. Short: the question is only
/// "is someone already listening", and the answer is local either way.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Where a cloud call goes, and over which wire.
pub enum Origin {
    /// THE LOCAL HOST — which is the fact every rule below actually asks about,
    /// so it is one variant and the wire is its payload, not a second variant.
    ///
    /// On unix that payload is the host's ZAP socket: ZAP is the fleet's PRIMARY
    /// transport and the CLI is first party, so locally it speaks the native wire —
    /// the HTTP view the host also serves exists for third parties, and we are not
    /// one. Windows has no unix socket to speak it over, so there the payload is
    /// the loopback base URL and the SAME host answers the SAME routes over that
    /// HTTP view. The wire differs; the peer does not.
    #[cfg(unix)]
    Local(PathBuf),
    #[cfg(not(unix))]
    Local(String),
    /// A published `api.*` origin over HTTPS. TLS terminates at the ingress and
    /// zaphttp has no handshake of its own yet, so a remote host is reached the
    /// way third parties reach it. This is the EXCEPTION, kept only until the ZAP
    /// transport carries its own session crypto.
    Http(String),
}

/// The ONE origin resolver for every cloud call. A loopback network resolves to
/// the local host, guaranteed to be listening by the time this returns; anything
/// else is passed through as HTTP — nothing started, nothing probed.
pub async fn origin(cfg: &Config) -> Result<Origin> {
    let api = network::active(cfg).api.trim_end_matches('/').to_string();
    match loopback_addr(&api) {
        Some(addr) => {
            let actual = ensure(&addr).await?;
            local_wire(&actual)
        }
        None => Ok(Origin::Http(api)),
    }
}

/// How the local host is reached on this platform — the ONE place the two wires
/// diverge, so nothing downstream has to know which it got.
#[cfg(unix)]
fn local_wire(_addr: &str) -> Result<Origin> {
    Ok(Origin::Local(zap_socket()?))
}

#[cfg(not(unix))]
fn local_wire(addr: &str) -> Result<Origin> {
    Ok(Origin::Local(format!("http://{addr}")))
}

/// The local host's ZAP socket. zip reads the wire off the address SHAPE, so a
/// path binds a unix socket — which is why this is a path and not a port.
#[cfg(unix)]
pub fn zap_socket() -> Result<PathBuf> {
    Ok(state_dir()?.join("host.zap.sock"))
}

/// The `host:port` to bind when `origin` is loopback, else `None`. The host binds
/// `tcp4`, so this always names the v4 loopback whatever spelling the URL used.
fn loopback_addr(origin: &str) -> Option<String> {
    let url = reqwest::Url::parse(origin).ok()?;
    // An IPv6 host arrives spelled with its brackets, which is not what parses as
    // an address. Everything loopback answers here — all of 127.0.0.0/8 and ::1 —
    // so the test is the address's own, not a list of spellings.
    let host = url.host_str()?.trim_start_matches('[').trim_end_matches(']');
    let local = host == "localhost"
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    local.then(|| format!("127.0.0.1:{}", url.port_or_known_default().unwrap_or(80)))
}

/// True when a host answers `/healthz`. Liveness is the HOST's own route — it
/// answers while every plugin is still cold — so this asks whether the router is
/// up, never whether any subsystem is.
///
/// Probed over the same wire every other local call uses, so "running" always
/// means the same thing as "reachable": on unix that is ZAP over the socket, and
/// a bound TCP port is never what running means; on Windows it is the HTTP view,
/// because that is the only local wire there.
#[cfg(unix)]
async fn healthy(_addr: &str) -> bool {
    let Ok(sock) = zap_socket() else { return false };
    let probe = crate::zap::send(&sock, &Method::GET, "/healthz", "", None);
    matches!(tokio::time::timeout(PROBE_TIMEOUT, probe).await, Ok(Ok(r)) if (200..300).contains(&r.status))
}

#[cfg(not(unix))]
pub(crate) async fn healthy(addr: &str) -> bool {
    use hanzo_client::{Http, Request, Transport};
    let http = Http::default();
    for path in ["/healthz", "/v1/openapi.json"] {
        let url = format!("http://{addr}{path}");
        let probe = http.send(Request::new(Method::GET, url));
        if matches!(tokio::time::timeout(PROBE_TIMEOUT, probe).await, Ok(Ok(r)) if (200..300).contains(&r.status)) {
            return true;
        }
    }
    false
}

/// Last loopback `host:port` recorded by [`spawn`], if present.
pub(crate) fn recorded_addr() -> Option<String> {
    std::fs::read_to_string(state_dir().ok()?.join("host.addr"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve the active local cloud address: `preferred` when healthy, else a
/// healthy address recorded in `host.addr`, else `preferred`.
pub(crate) async fn effective_addr(preferred: &str) -> String {
    if healthy(preferred).await {
        return preferred.to_string();
    }
    if let Some(rec) = recorded_addr() {
        if rec != preferred && healthy(&rec).await {
            return rec;
        }
    }
    preferred.to_string()
}

/// Pick a free bind address starting at `preferred`. When `preferred` is
/// occupied by a non-cloud listener (such as `hanzo-node` on `:3690`), step
/// upward through the next 10 ports and return the first bindable address.
fn pick_bind_addr(preferred: &str) -> String {
    let Ok(sock) = preferred.parse::<std::net::SocketAddr>() else {
        return preferred.to_string();
    };
    if std::net::TcpStream::connect_timeout(&sock, Duration::from_millis(150)).is_err() {
        return preferred.to_string();
    }
    for offset in 1..=10u16 {
        let port = sock.port().saturating_add(offset);
        if port == sock.port() {
            break;
        }
        if std::net::TcpListener::bind((sock.ip(), port)).is_ok() {
            return format!("{}:{port}", sock.ip());
        }
    }
    preferred.to_string()
}

/// Reuse a running host, or start one and wait for it to listen. Returns the
/// `host:port` address that is actually serving the local cloud host.
pub(crate) async fn ensure(preferred: &str) -> Result<String> {
    let current = effective_addr(preferred).await;
    if healthy(&current).await {
        return Ok(current); // already serving — never double-start
    }
    let bind = pick_bind_addr(preferred);
    let bin = binary()?;
    let mut child = spawn(&bin, &bind)?;
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if healthy(&bind).await {
            return Ok(bind);
        }
        // A host that died has already written why. Surfacing its exit beats
        // spending the whole timeout to report a generic one.
        if let Some(status) = child.try_wait().context("waiting on the local cloud host")? {
            bail!("local cloud host exited ({status}) — see {}", log_path()?.display());
        }
        if Instant::now() >= deadline {
            bail!(
                "local cloud host did not listen on {bind} within {}s — see {}",
                READY_TIMEOUT.as_secs(),
                log_path()?.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Locate the host binary: `$HANZO_HOST_BIN`, else `bin/host` in the default
/// hanzoai/cloud checkout. Deliberately NOT `$PATH` — `host` there is the DNS
/// lookup tool, and running that instead would be a baffling failure. The
/// override names the BINARY rather than the checkout because the host resolves
/// its plugins as siblings of its own path, so the directory is the real unit.
fn binary() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("HANZO_HOST_BIN") {
        let bin = PathBuf::from(p);
        if bin.is_file() {
            return Ok(bin);
        }
        bail!("HANZO_HOST_BIN points to missing binary {}", bin.display());
    }
    let home = dirs::home_dir().unwrap_or_default();
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from));
    let mut candidates = vec![default_bin()];
    for name in if cfg!(windows) { ["hanzo-cloud.exe", "cloud.exe"] } else { ["hanzo-cloud", "cloud"] } {
        if let Some(dir) = &exe_dir {
            candidates.push(dir.join(name));
        }
        candidates.push(home.join(".local").join("bin").join(name));
    }
    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    if let Ok(found) = which::which("hanzo-cloud") {
        return Ok(found);
    }
    bail!(
        "no local cloud host at {}.\n\
         Install `hanzo-cloud` via `hanzo upgrade cloud`, build it in hanzoai/cloud,\n\
         or set HANZO_HOST_BIN to a host binary.",
        default_bin().display()
    );
}

fn default_bin() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join("work/hanzo/cloud/bin/host")
}

/// Start the host detached, logging to the state dir.
fn spawn(bin: &Path, addr: &str) -> Result<Child> {
    let state = state_dir()?;
    let key = at_rest_key(&state)?;
    let log = std::fs::File::create(state.join("host.log"))
        .with_context(|| format!("creating {}", state.join("host.log").display()))?;

    let mut cmd = Command::new(bin);
    cmd.arg("-addr").arg(addr);
    cmd.env("CLOUD_LISTEN", addr);
    cmd.env("CLOUD_HEALTH_LISTEN", "127.0.0.1:19090");
    cmd.env("CLOUD_ENABLE_STAGED", "functions");
    // ZAP is the host's other listener and the one the CLI dials. zip reads the
    // wire off the address SHAPE, so a path binds a unix socket — which keeps a
    // second port off every interface for a purely local daemon. Asking for one
    // on Windows would only fail to bind, so there the host listens on TCP alone.
    #[cfg(unix)]
    cmd.arg("-zap").arg(zap_socket()?);
    // The host defaults to /var/lib/cloud, which a developer cannot write.
    // Local state belongs beside the rest of the CLI's.
    if let Some(k) = key {
        cmd.env(MASTER_ENV, k);
    }
    cmd.env("CLOUD_DATA_DIR", state.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().context("duplicating the host log handle")?))
        .stderr(Stdio::from(log));
    detach(&mut cmd);

    let child = cmd.spawn().with_context(|| format!("starting {}", bin.display()))?;
    // The pid is how `stop` finds it in a LATER process. Dropping the handle here
    // does not signal the child — std never kills on drop — which is what lets the
    // daemon outlive the command that started it.
    std::fs::write(state.join("host.pid"), child.id().to_string())
        .with_context(|| format!("writing {}", state.join("host.pid").display()))?;
    std::fs::write(state.join("host.addr"), addr)
        .with_context(|| format!("writing {}", state.join("host.addr").display()))?;
    Ok(child)
}

/// Put the host in its own process group so the Ctrl-C that interrupts the CLI
/// does not also kill the daemon it just started.
#[cfg(unix)]
pub(crate) fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(windows)]
pub(crate) fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
}

#[cfg(all(not(unix), not(windows)))]
pub(crate) fn detach(_cmd: &mut Command) {}

// ---- the at-rest key -----------------------------------------------------------

/// The variable the cloud reads its at-rest master key from: base64 of 32
/// bytes. Every store the host opens is sealed under it; without it they fail
/// closed.
const MASTER_ENV: &str = "CLOUD_KMS_MASTER_KEY_REF";

/// SHA-256 of the fixed development key that pre-release builds of `hanzo up`
/// wrote to `~/.hanzo/cloud/master.key`. An at-rest key belongs to one install,
/// so this one is recognised by its digest and never used.
const SHARED_KEY_SHA256: &str = "cd80b74bd7fc76170d3355339fbe4797ac5ae226aa5f28adff8512b990e48faf";

/// 32 fresh bytes, base64 — the shape the cloud reads its at-rest key in. From
/// the OS generator, never a derivation: a key a second machine could guess is
/// not one.
pub fn key() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn shared(key: &str) -> bool {
    format!("{:x}", Sha256::digest(key.trim().as_bytes())) == SHARED_KEY_SHA256
}

/// The key the host starts with. One the caller's environment already names is
/// theirs and passes through untouched (`None`), because the stores sealed
/// under it open only under it. Otherwise it is this install's own.
fn at_rest_key(state: &Path) -> Result<Option<String>> {
    if let Ok(k) = std::env::var(MASTER_ENV) {
        if !k.trim().is_empty() {
            if shared(&k) {
                bail!("{MASTER_ENV} names the shared development key; unset it and the local host uses a key of its own");
            }
            return Ok(None);
        }
    }
    install_key(state).map(Some)
}

/// This install's key: made once in `<state>/master.key`, owner-only, and read
/// back on every start after — including by a concurrent start that lost the
/// race to make it. It is never regenerated, since replacing it strands every
/// store sealed under it, so a malformed file is an error, not a key to
/// overwrite.
fn install_key(state: &Path) -> Result<String> {
    let path = state.join("master.key");
    if let Err(e) = hanzo_gen::private::create(&path, key().as_bytes()) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(e).with_context(|| format!("creating {}", path.display()));
        }
    }
    let k = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let k = k.trim();
    let whole = matches!(base64::engine::general_purpose::STANDARD.decode(k), Ok(b) if b.len() == 32);
    if !whole || shared(k) {
        bail!(
            "{} is not an at-rest key of this install's own (base64 of 32 bytes); the stores in {} are sealed under it",
            path.display(),
            state.join("data").display()
        );
    }
    Ok(k.to_string())
}

/// Retire the local cloud state pre-release builds of `hanzo up` kept in
/// `~/.hanzo/cloud`: a store sealed under the shared development key, and that
/// key. Nothing reads the directory any more, and only the cloud that wrote a
/// store can re-seal it, so both are removed; the local host seals a fresh
/// store under this install's own key. Runs on every invocation, and once it
/// has run it costs one failed open.
pub fn retire_shared() {
    let Some(home) = dirs::home_dir() else { return };
    let dir = home.join(".hanzo").join("cloud");
    match retire(&dir, shared) {
        Ok(true) => eprintln!(
            "{} removed the local cloud state in {} and its development key; the local host now keeps a key of its own",
            "→".cyan(),
            dir.display()
        ),
        Ok(false) => {}
        Err(e) => eprintln!("{} {e:#}", "warning:".yellow()),
    }
}

/// Remove `dir`'s store and key when `is_shared` recognises the key. The store
/// goes first: the key file is the marker, so a removal that fails part-way is
/// taken up again by the next invocation.
fn retire(dir: &Path, is_shared: fn(&str) -> bool) -> Result<bool> {
    let key = dir.join("master.key");
    match std::fs::read_to_string(&key) {
        Ok(k) if is_shared(&k) => {}
        _ => return Ok(false),
    }
    let data = dir.join("data");
    if data.exists() {
        std::fs::remove_dir_all(&data).with_context(|| format!("removing {}", data.display()))?;
    }
    std::fs::remove_file(&key).with_context(|| format!("removing {}", key.display()))?;
    Ok(true)
}

/// `${XDG_DATA_HOME}/hanzo/host` — the local host's pid, log, socket and data.
fn state_dir() -> Result<PathBuf> {
    let dir = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("hanzo")
        .join("host");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

fn log_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("host.log"))
}

/// The pid recorded by the last [`spawn`], if the process is still alive.
pub(crate) fn running_pid() -> Option<i32> {
    let pid: i32 = std::fs::read_to_string(state_dir().ok()?.join("host.pid")).ok()?.trim().parse().ok()?;
    alive(pid).then_some(pid)
}

/// Signal 0 asks "may I signal this pid" without sending anything — the standard
/// liveness test, and the only way to tell a live daemon from a stale pidfile.
#[cfg(unix)]
fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(windows)]
pub(crate) fn win_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let filter = format!("PID eq {pid}");
    Command::new("tasklist")
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(&format!(",\"{pid}\"")))
}

#[cfg(windows)]
fn alive(pid: i32) -> bool {
    win_alive(pid)
}

#[cfg(all(not(unix), not(windows)))]
fn alive(_pid: i32) -> bool {
    false
}

// ---- `hanzo host <verb>` ------------------------------------------------------

/// `hanzo host start` — bring the local host up (and warm nothing else: its
/// plugins still start on the first request that needs them).
pub async fn start(cfg: &Config) -> Result<()> {
    let (api, preferred) = local_origin(cfg)?;
    let current = effective_addr(&preferred).await;
    let existed = healthy(&current).await;
    let actual = ensure(&preferred).await?;
    let shown = if actual == preferred { api } else { format!("http://{actual}") };
    let verb = if existed { "already running" } else { "started" };
    println!("{} local cloud host {} at {}", "✓".green(), verb, shown.cyan());
    Ok(())
}

/// `hanzo host status` — is it up, where, and as which pid.
pub async fn status(cfg: &Config) -> Result<()> {
    let (api, preferred) = local_origin(cfg)?;
    let addr = effective_addr(&preferred).await;
    let shown = if addr == preferred { api } else { format!("http://{addr}") };
    if healthy(&addr).await {
        match running_pid() {
            Some(pid) => println!("{} running at {} (pid {pid})", "●".green(), shown.cyan()),
            // Serving, but not by a process this CLI started — a `make run`, a
            // container, whatever. Reported honestly rather than claimed.
            None => println!("{} running at {} (started elsewhere)", "●".green(), shown.cyan()),
        }
        println!("  logs {}", log_path()?.display().to_string().dimmed());
    } else {
        println!("{} not running ({})", "○".dimmed(), shown.dimmed());
    }
    Ok(())
}

/// `hanzo host stop` — SIGTERM the host, which drains zip's shutdown hooks and
/// stops every plugin child it started.
pub async fn stop(cfg: &Config) -> Result<()> {
    let (api, preferred) = local_origin(cfg)?;
    let addr = effective_addr(&preferred).await;
    let shown = if addr == preferred { api } else { format!("http://{addr}") };
    // Liveness is checked BEFORE the pidfile is trusted. A pid alone is not proof:
    // pids are recycled, so a stale file plus an unlucky wrap would aim SIGTERM at
    // whatever process inherited the number. Nothing serving means nothing to stop,
    // whatever the file says.
    if !healthy(&addr).await {
        let dir = state_dir()?;
        let _ = std::fs::remove_file(dir.join("host.pid"));
        let _ = std::fs::remove_file(dir.join("host.addr"));
        println!("{} not running", "○".dimmed());
        return Ok(());
    }
    let Some(pid) = running_pid() else {
        bail!("{shown} is served by a host this CLI did not start — stop it where it was started");
    };
    terminate(pid)?;
    let deadline = Instant::now() + READY_TIMEOUT;
    while alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if alive(pid) {
        bail!("local cloud host (pid {pid}) did not exit within {}s", READY_TIMEOUT.as_secs());
    }
    let dir = state_dir()?;
    let _ = std::fs::remove_file(dir.join("host.pid"));
    let _ = std::fs::remove_file(dir.join("host.addr"));
    println!("{} local cloud host stopped", "✓".green());
    Ok(())
}

/// SIGTERM, never SIGKILL: the host's whole shutdown contract is that the signal
/// reaches its children, and SIGKILL is precisely what leaves them orphaned.
#[cfg(unix)]
fn terminate(pid: i32) -> Result<()> {
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        bail!("signalling pid {pid}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn terminate(pid: i32) -> Result<()> {
    let status = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("terminating local cloud host pid {pid}"))?;
    if !status.success() && alive(pid) {
        bail!("taskkill failed for pid {pid} ({status})");
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn stop_recorded_pid() -> Result<Option<i32>> {
    let Some(pid) = running_pid() else {
        return Ok(None);
    };
    terminate(pid)?;
    let dir = state_dir()?;
    let _ = std::fs::remove_file(dir.join("host.pid"));
    let _ = std::fs::remove_file(dir.join("host.addr"));
    Ok(Some(pid))
}

#[cfg(all(not(unix), not(windows)))]
fn terminate(_pid: i32) -> Result<()> {
    bail!("the local cloud host is a unix daemon")
}

/// The active network's api origin, refused unless it is local — `hanzo host` is
/// about the LOCAL host, and silently operating on `mainnet` would be a trap.
/// Returns the origin as written AND the `host:port` it resolves to: the first is
/// what a human is shown, the second is what a probe dials, and deriving the
/// second twice is how they drift.
fn local_origin(cfg: &Config) -> Result<(String, String)> {
    let api = network::active(cfg).api.trim_end_matches('/').to_string();
    let Some(addr) = loopback_addr(&api) else {
        bail!(
            "the active network points at {api}, which is not local — \
             run `hanzo network use local` to work against a local cloud host"
        );
    };
    Ok((api, addr))
}

// ---- `hanzo host serve` -------------------------------------------------------

/// Resolve the ONE cloud binary (`HANZO_CLOUD_BIN`, then PATH), shared with
/// `hanzo chain up --with-cloud` — so "where is cloud?" is answered in exactly
/// one place.
pub fn resolve_cloud_bin() -> Option<PathBuf> {
    crate::commands::launch::resolve("HANZO_CLOUD_BIN", &["hanzo-cloud", "cloud"])
}

/// `hanzo host serve [service] [-- args…]` — the Hanzo Cloud API in the
/// FOREGROUND: the whole API (`cloud`, the default) or one subsystem alone
/// (iam | kms | gateway | storage | pubsub). The service name is the Go
/// binary's own subcommand, and the binary is the authority on which names it
/// serves — an unknown one is its error, not a guess here. We never BUILD it
/// (CI/CD does). This is what `hanzo up` used to do; `up` now boots k3s, and
/// the old spelling forwards here for one release.
pub async fn serve(service: String, passthrough: Vec<String>) -> Result<()> {
    let bin = resolve_cloud_bin().ok_or_else(|| {
        anyhow!(
            "cloud binary not found. Set HANZO_CLOUD_BIN=/path/to/hanzo-cloud or put \
             `hanzo-cloud` on PATH (we do not build it here — CI/CD does)."
        )
    })?;
    if service == "cloud" {
        println!("{} running the Hanzo Cloud API", "→".cyan());
    } else {
        println!("{} running the {} service", "→".cyan(), service.cyan().bold());
    }
    let mut argv = vec![service];
    argv.extend(passthrough);
    crate::commands::launch::exec(&bin, &argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_recognised_by_every_spelling() {
        assert_eq!(loopback_addr("http://localhost:3690").as_deref(), Some("127.0.0.1:3690"));
        assert_eq!(loopback_addr("http://127.0.0.1:3690").as_deref(), Some("127.0.0.1:3690"));
        // The host binds tcp4, so a v6 spelling still resolves to the v4 loopback.
        assert_eq!(loopback_addr("http://[::1]:3690").as_deref(), Some("127.0.0.1:3690"));
    }

    #[test]
    fn a_default_port_is_filled_in() {
        assert_eq!(loopback_addr("http://localhost").as_deref(), Some("127.0.0.1:80"));
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "hanzo-host-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Made once, owner-only, a whole 32-byte key, and the same key every start
    /// after — never regenerated under stores sealed with it.
    #[test]
    fn an_install_key_is_made_once_and_kept() {
        let state = scratch("key");
        let k = install_key(&state).unwrap();
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&k).unwrap().len(), 32);
        assert_eq!(install_key(&state).unwrap(), k);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state.join("master.key")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "must be owner-only, got {mode:o}");
        }
        let _ = std::fs::remove_dir_all(&state);
    }

    /// Two installs never share a key.
    #[test]
    fn installs_never_share_a_key() {
        let (a, b) = (scratch("a"), scratch("b"));
        assert_ne!(install_key(&a).unwrap(), install_key(&b).unwrap());
        assert!(!shared(&key()));
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// A malformed key file is refused and left as it is: overwriting it would
    /// strand whatever was sealed under the key it used to hold.
    #[test]
    fn a_malformed_key_is_refused_not_replaced() {
        let state = scratch("bad");
        std::fs::write(state.join("master.key"), "not a key").unwrap();
        assert!(install_key(&state).is_err());
        assert_eq!(std::fs::read_to_string(state.join("master.key")).unwrap(), "not a key");
        let _ = std::fs::remove_dir_all(&state);
    }

    /// An install holding a key of its own is left alone; one holding the
    /// shared key loses its store and key, store first, exactly once.
    #[test]
    fn only_a_shared_install_is_retired() {
        let dir = scratch("retire");
        std::fs::create_dir_all(dir.join("data").join("kms")).unwrap();
        std::fs::write(dir.join("data").join("kms").join("org.db"), b"sealed").unwrap();
        std::fs::write(dir.join("master.key"), key()).unwrap();

        assert!(!retire(&dir, shared).unwrap());
        assert!(dir.join("master.key").exists() && dir.join("data").exists());

        assert!(retire(&dir, |_| true).unwrap());
        assert!(!dir.join("master.key").exists());
        assert!(!dir.join("data").exists());
        assert!(!retire(&dir, |_| true).unwrap(), "nothing left to retire");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_origins_start_nothing() {
        // The predicate that gates every spawn: a remote origin must never match,
        // or `hanzo` against mainnet would try to boot a cloud on the laptop.
        assert_eq!(loopback_addr("https://api.hanzo.ai"), None);
        assert_eq!(loopback_addr("https://localhost.attacker.example"), None);
        assert_eq!(loopback_addr("not a url"), None);
    }

    #[test]
    fn pick_bind_addr_moves_off_occupied_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let occupied = listener.local_addr().unwrap().to_string();
        let picked = pick_bind_addr(&occupied);
        assert_ne!(picked, occupied);
        assert!(std::net::TcpListener::bind(&picked).is_ok());
        drop(listener);
        assert_eq!(pick_bind_addr(&occupied), occupied);
    }
}
