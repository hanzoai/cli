//! `hanzo ssh MACHINE` — a shell on a Hanzo machine, signed in as you.
//!
//! A machine's sshd is never a public route. Reaching one takes a hanzo.id
//! sign-in, and the network decides who may dial which machine:
//!
//! - `--via zt` (the default) dials the fabric service `ssh.MACHINE.hanzo`. The
//!   dial policy on that service, set from IAM roles, is the whole access list.
//!   The tunnel listens on 127.0.0.1 only (`zt tunnel proxy --bind`), on a port
//!   picked for this one session, and stops when ssh exits.
//! - `--via access` reaches `ssh-MACHINE.hanzo.ai`, an Access application whose
//!   identity provider is Hanzo IAM, through `cloudflared access ssh`. The same
//!   name in a browser is a terminal, so the command prints it as a link.
//!
//! ssh's own authentication still applies on top: the network decides who may
//! reach the port, the machine decides who may log in.

use crate::commands::launch;
use crate::commands::link::{zt, Caller, Signer};
use crate::config::Config;
use anyhow::{anyhow, bail, Context, Result};
use colored::*;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How a session reaches the machine.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Via {
    /// Hanzo ZT: the fabric service ssh.MACHINE.hanzo, dial policy from IAM roles
    #[default]
    Zt,
    /// Cloudflare Access with Hanzo IAM as its identity provider
    Access,
}

/// The zone Access applications live in.
const ACCESS_ZONE: &str = "hanzo.ai";

/// How long the tunnel may take to sign in and open its listener.
const READY: Duration = Duration::from_secs(45);

/// `hanzo ssh MACHINE [-l USER] [--via zt|access] [-- ARGS…]`.
pub async fn run(
    cfg: &mut Config,
    machine: String,
    user: Option<String>,
    via: Via,
    args: Vec<String>,
) -> Result<()> {
    let machine = machine_name(&machine)?;
    let ssh = launch::resolve("HANZO_SSH_BIN", &["ssh"]).ok_or_else(|| {
        anyhow!("no ssh client on PATH (OpenSSH ships with macOS, Linux and Windows 10+)")
    })?;
    match via {
        Via::Zt => over_zt(cfg, &ssh, &machine, user.as_deref(), &args).await,
        Via::Access => over_access(&ssh, &machine, user.as_deref(), &args),
    }
}

async fn over_zt(
    cfg: &mut Config,
    ssh: &Path,
    machine: &str,
    user: Option<&str>,
    args: &[String],
) -> Result<()> {
    let service = service_name(machine);
    let caller = Caller::sign_in(cfg, None).await?;
    let who = format!("{}/{}", caller.who.owner, caller.who.name);
    let session = zt::Session::open(&caller.token).await?.ok_or_else(|| {
        anyhow!("{who} has no identity on Hanzo ZT: ask an admin to grant dial on {service}")
    })?;
    // A dial whose identity may host something would also become a host for
    // it (see `Session::dial_only`); refuse before any listener opens.
    let checked = session.dial_only(&who).await;
    session.close().await;
    checked?;

    let bin = zt::resolve_or_install().await?;
    if !binds_loopback(&bin)? {
        bail!(
            "{} cannot keep its listener on this machine (no `tunnel proxy --bind`): \
             upgrade zt, or use --via access",
            bin.display()
        );
    }
    let port = free_port()?;
    let token_command = Signer::default().tunnel_command(cfg)?;
    let mut tunnel = Tunnel(
        Command::new(&bin)
            .args(proxy_args(&service, port, &token_command))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?,
    );
    eprintln!("{} {service} via Hanzo ZT on 127.0.0.1:{port}", "→".green());
    tunnel.ready(port)?;
    launch::exec(ssh, &zt_ssh_args(machine, port, user, args))
}

fn over_access(ssh: &Path, machine: &str, user: Option<&str>, args: &[String]) -> Result<()> {
    let cloudflared = launch::resolve("HANZO_CLOUDFLARED_BIN", &["cloudflared"]).ok_or_else(|| {
        anyhow!("--via access needs cloudflared on PATH (https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/)")
    })?;
    let host = access_host(machine);
    eprintln!(
        "{} {host} through Access; in a browser: {}",
        "→".green(),
        format!("https://{host}").cyan()
    );
    launch::exec(ssh, &access_ssh_args(&cloudflared, &host, user, args))
}

/// Accept the same local spelling used by discovery. Only a single label
/// reaches the IAM dialer. This never looks up the name on the LAN.
fn machine_name(s: &str) -> Result<String> {
    let name = s.trim().to_ascii_lowercase();
    let l = name
        .strip_suffix(".local")
        .or_else(|| name.strip_suffix(".local."))
        .unwrap_or(&name);
    let inner = |i: usize| i > 0 && i + 1 < l.len();
    if l.is_empty()
        || l.len() > 63
        || !l
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || b.is_ascii_digit() || (b == b'-' && inner(i)))
    {
        bail!("Invalid machine {s:?}. Use one DNS label with an optional .local suffix.");
    }
    Ok(l.to_owned())
}

/// The fabric service that carries a machine's sshd.
fn service_name(machine: &str) -> String {
    format!("ssh.{machine}.hanzo")
}

/// The Access application's hostname: one label under the zone, so the zone's
/// certificate covers it.
fn access_host(machine: &str) -> String {
    format!("ssh-{machine}.{ACCESS_ZONE}")
}

/// The key the machine's host key is remembered under. The address is a
/// loopback port that changes every session, so known_hosts must not key on it.
fn host_key_alias(machine: &str) -> String {
    format!("{machine}.hanzo")
}

/// `zt tunnel proxy SERVICE:PORT --bind 127.0.0.1 …`.
fn proxy_args(service: &str, port: u16, token_command: &str) -> Vec<String> {
    let mut a = zt::args(
        &zt::Mode::Proxy {
            service: service.to_string(),
            port,
        },
        token_command,
    );
    a.extend(["--bind".to_string(), Ipv4Addr::LOCALHOST.to_string()]);
    a
}

fn destination(host: &str, user: Option<&str>) -> String {
    match user {
        Some(u) => format!("{u}@{host}"),
        None => host.to_string(),
    }
}

fn zt_ssh_args(machine: &str, port: u16, user: Option<&str>, args: &[String]) -> Vec<String> {
    let mut a = vec![
        "-p".to_string(),
        port.to_string(),
        "-o".to_string(),
        format!("HostKeyAlias={}", host_key_alias(machine)),
        "-o".to_string(),
        "CheckHostIP=no".to_string(),
        destination(&Ipv4Addr::LOCALHOST.to_string(), user),
    ];
    a.extend(args.iter().cloned());
    a
}

fn access_ssh_args(
    cloudflared: &Path,
    host: &str,
    user: Option<&str>,
    args: &[String],
) -> Vec<String> {
    let mut a = vec![
        "-o".to_string(),
        format!(
            "ProxyCommand={} access ssh --hostname %h",
            shell_quote(&cloudflared.display().to_string())
        ),
        destination(host, user),
    ];
    a.extend(args.iter().cloned());
    a
}

/// ssh runs ProxyCommand through a shell; quote a path that needs it.
fn shell_quote(s: &str) -> String {
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-+:".contains(&b))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Whether this zt can keep a proxy listener on loopback.
fn binds_loopback(bin: &PathBuf) -> Result<bool> {
    let out = Command::new(bin)
        .args(["tunnel", "proxy", "--help"])
        .output()
        .with_context(|| format!("running {} tunnel proxy --help", bin.display()))?;
    Ok(help_has_bind(&String::from_utf8_lossy(&out.stdout)))
}

fn help_has_bind(help: &str) -> bool {
    help.lines().any(|l| l.trim_start().starts_with("--bind "))
}

/// A loopback port free right now. The listener closes before zt opens it; a
/// race loses only this session, and zt then exits, which `ready` reports.
fn free_port() -> Result<u16> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("finding a free loopback port")?;
    Ok(l.local_addr()?.port())
}

/// The tunnel process; dropped, it stops.
struct Tunnel(Child);

impl Tunnel {
    /// Wait for the listener, or report why zt exited first.
    fn ready(&mut self, port: u16) -> Result<()> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let start = Instant::now();
        while start.elapsed() < READY {
            if let Some(status) = self.0.try_wait()? {
                let mut err = String::new();
                if let Some(mut e) = self.0.stderr.take() {
                    use std::io::Read;
                    let _ = e.read_to_string(&mut err);
                }
                let tail: Vec<&str> = err.lines().rev().take(5).collect();
                bail!(
                    "zt exited ({status}) before its listener opened:\n{}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        bail!("zt's listener did not open within {}s", READY.as_secs())
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_is_one_lowercase_label() {
        assert_eq!(machine_name(" DGX ").unwrap(), "dgx");
        for bad in [
            "",
            ".local",
            "dgx..local",
            "dgx.local..",
            "dgx.local.local",
            "dgx.lan",
            "dgx.local.example",
            "room.dgx.local",
            "user@dgx.local",
            "dgx.local:22",
            "dgx-.local",
            "-dgx.local",
            "dgx .local",
            &format!("{}.local", "a".repeat(64)),
            "-dgx",
            "dgx-",
            "d g x",
            "dgx;id",
            &"a".repeat(64),
        ] {
            assert!(machine_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn local_names_use_the_same_service_and_known_host() {
        for label in ["evo", "ra", "dgx", "isis", "gpu-1"] {
            for name in [format!("{label}.local"), format!(" {label}.LOCAL. ")] {
                let machine = machine_name(&name).unwrap();
                assert_eq!(machine, label);
                assert_eq!(service_name(&machine), service_name(label));
                assert_eq!(access_host(&machine), access_host(label));
                assert_eq!(host_key_alias(&machine), host_key_alias(label));
            }
        }
        assert_ne!(machine_name("eov.local").unwrap(), "evo");
        assert_eq!(
            machine_name(&format!("{}.local", "a".repeat(63)))
                .unwrap()
                .len(),
            63
        );
    }

    #[test]
    fn names_follow_the_machine() {
        assert_eq!(service_name("dgx"), "ssh.dgx.hanzo");
        assert_eq!(access_host("van"), "ssh-van.hanzo.ai");
        assert_eq!(host_key_alias("evo"), "evo.hanzo");
    }

    #[test]
    fn the_tunnel_listens_on_loopback_only() {
        let a = proxy_args("ssh.dgx.hanzo", 40022, "/bin/hanzo auth token");
        assert_eq!(&a[..3], ["tunnel", "proxy", "ssh.dgx.hanzo:40022"]);
        let bind = a.iter().position(|x| x == "--bind").expect("--bind");
        assert_eq!(a[bind + 1], "127.0.0.1");
        let tc = a
            .iter()
            .position(|x| x == "--token-command")
            .expect("--token-command");
        assert_eq!(a[tc + 1], "/bin/hanzo auth token");
    }

    #[test]
    fn ssh_dials_the_local_port_and_remembers_the_machine_key() {
        let a = zt_ssh_args("dgx", 40022, Some("z"), &["uptime".into()]);
        assert_eq!(
            a,
            [
                "-p",
                "40022",
                "-o",
                "HostKeyAlias=dgx.hanzo",
                "-o",
                "CheckHostIP=no",
                "z@127.0.0.1",
                "uptime"
            ]
        );
        assert_eq!(
            zt_ssh_args("van", 1, None, &[]).last().unwrap(),
            "127.0.0.1"
        );
    }

    #[test]
    fn access_runs_cloudflared_as_the_proxy_command() {
        let a = access_ssh_args(
            Path::new("/opt/my tools/cloudflared"),
            "ssh-dgx.hanzo.ai",
            None,
            &[],
        );
        assert_eq!(
            a,
            [
                "-o",
                "ProxyCommand='/opt/my tools/cloudflared' access ssh --hostname %h",
                "ssh-dgx.hanzo.ai"
            ]
        );
        let plain = access_ssh_args(Path::new("/usr/local/bin/cloudflared"), "h", Some("z"), &[]);
        assert_eq!(
            plain[1],
            "ProxyCommand=/usr/local/bin/cloudflared access ssh --hostname %h"
        );
        assert_eq!(plain[2], "z@h");
    }

    #[test]
    fn a_zt_without_bind_is_refused() {
        assert!(help_has_bind(
            "Flags:\n      --bind string   IPv4 address\n  -h, --help"
        ));
        assert!(!help_has_bind(
            "Flags:\n  -h, --help   help for proxy\n      --binding x"
        ));
        assert!(!help_has_bind(""));
    }

    #[test]
    fn a_free_port_is_on_loopback_and_nonzero() {
        let p = free_port().unwrap();
        assert!(p > 0);
        TcpListener::bind((Ipv4Addr::LOCALHOST, p)).expect("the port is still free");
    }
}
