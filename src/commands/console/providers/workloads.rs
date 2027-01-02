//! Unified Workload Census & Correlated Incident Diagnostics.
//! Unifies Kubernetes pods, embedded Cloud plugins (sharing the Cloud PID without
//! double-counting), external plugin processes, systemd units, native processes,
//! VMs and local inference workers into one model.
//!
//! Every process is placed by its cgroup first (`providers::cgroup`): one in a
//! kubelet cgroup is the Pod's, counted on the Pod's row, whatever its name — the
//! in-cluster `cloud` is not a host process and a pod's `engine` is not a host
//! inference worker. Only host processes are classified by name.

use crate::commands::console::providers::cgroup::{self, Place};
use crate::commands::console::providers::kubernetes::ResourceRow;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WorkloadRuntime {
    Pod,
    #[allow(dead_code)] // named by the runtime column; no provider reports one yet
    EmbeddedPlugin,
    ExternalPlugin,
    Systemd,
    Chain,
    Inference,
    Agent,
    Database,
    Vm,
    Process,
}

impl WorkloadRuntime {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pod => "Pod",
            Self::EmbeddedPlugin => "Embedded",
            Self::ExternalPlugin => "ExtPlugin",
            Self::Systemd => "Systemd",
            Self::Chain => "Chain",
            Self::Inference => "Inference",
            Self::Agent => "Agent",
            Self::Database => "Database",
            Self::Vm => "VM",
            Self::Process => "Process",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UnifiedWorkload {
    pub name: String,
    pub runtime: WorkloadRuntime,
    pub host: String,
    pub pid: Option<u32>,
    pub ppid: Option<u32>,
    pub status: String,
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub detail: String,
    pub unhealthy: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Anomaly {
    pub severity: &'static str,
    pub code: &'static str,
    pub title: String,
    pub evidence: String,
    pub remediation: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CensusSnapshot {
    pub hostname: String,
    /// Running jobs, services, chains, inference engines, databases, VMs, and K8s pods
    /// (coding agents are strictly separated into `agents`).
    pub workloads: Vec<UnifiedWorkload>,
    /// Detected local coding agent CLI processes (`agy`, `claude`, `codex`, `opencode`, etc.).
    #[serde(default)]
    pub agents: Vec<UnifiedWorkload>,
    pub embedded_plugins: Vec<String>,
    pub standalone_legacy_plugins: Vec<String>,
    pub postgres_backends: usize,
    pub quasar_port_2380_open: bool,
    pub cloud_version: Option<String>,
    pub cloud_revision: Option<String>,
    pub anomalies: Vec<Anomaly>,
}

const EMBEDDED_IN_CLOUD_V851501: &[&str] = &["commerce", "dns", "skills"];

/// A process as `ps` lists it, with the place its cgroup puts it in.
struct Proc {
    pid: Option<u32>,
    ppid: Option<u32>,
    cpu: f32,
    mem: f32,
    comm: String,
    args: String,
    place: Place,
}

/// What a Pod's processes add up to on the host.
#[derive(Default)]
struct PodUse {
    procs: usize,
    cpu: f32,
    mem: f32,
}

/// The host's processes, each placed by `<proc_root>/<pid>/cgroup`.
fn read_processes(proc_root: &Path) -> Vec<Proc> {
    let Ok(out) = Command::new("ps")
        .args(["-eo", "pid,ppid,pcpu,pmem,comm,args"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                return None;
            }
            let pid = parts[0].parse::<u32>().ok();
            Some(Proc {
                pid,
                ppid: parts[1].parse::<u32>().ok(),
                cpu: parts[2].parse::<f32>().unwrap_or(0.0),
                mem: parts[3].parse::<f32>().unwrap_or(0.0),
                comm: parts[4].to_string(),
                args: if parts.len() > 5 {
                    parts[5..].join(" ")
                } else {
                    parts[4].to_string()
                },
                place: pid.map_or(Place::Host, |p| cgroup::place_of(proc_root, p)),
            })
        })
        .collect()
}

/// Which row of `pods` a cgroup place names: by container id first, else by the
/// Pod's uid (the pause container and the Pod's own cgroup carry only the uid).
struct PodIndex<'a> {
    by_container: HashMap<&'a str, usize>,
    by_uid: HashMap<&'a str, usize>,
}

impl<'a> PodIndex<'a> {
    fn new(pods: &'a [ResourceRow]) -> Self {
        let mut by_container = HashMap::new();
        let mut by_uid = HashMap::new();
        for (i, pod) in pods.iter().enumerate() {
            if !pod.uid.is_empty() {
                by_uid.insert(pod.uid.as_str(), i);
            }
            for id in &pod.containers {
                by_container.insert(id.as_str(), i);
            }
        }
        Self {
            by_container,
            by_uid,
        }
    }

    fn resolve(&self, uid: Option<&str>, container: Option<&str>) -> Option<usize> {
        container
            .and_then(|id| self.by_container.get(id))
            .or_else(|| uid.and_then(|u| self.by_uid.get(u)))
            .copied()
    }
}

/// VM monitors: a process of one of these on the host is a VM.
fn is_vm_monitor(comm: &str) -> bool {
    comm.starts_with("qemu-system")
        || matches!(
            comm,
            "cloud-hypervisor" | "firecracker" | "vfkit" | "krunkit"
        )
}

/// Known local coding agent binary names (lowercase basenames).
const KNOWN_AGENT_BINS: &[&str] = &[
    "agy",
    "antigravity",
    "claude",
    "codex",
    "cursor-agent",
    "gemini",
    "opencode",
    "hanzo-gen",
    "gen",
];

/// Script/package runtimes whose first entry/script token may name a coding agent.
const AGENT_RUNTIMES: &[&str] = &["node", "bun", "deno", "python", "python3", "uv", "npx"];

/// Interactive shells that must never be classified as coding agents even when
/// their arguments reference `.claude/` or `.codex/` snapshots/configs.
const SHELL_BINS: &[&str] = &[
    "zsh", "bash", "sh", "fish", "dash", "csh", "tcsh", "ksh",
];

/// Subcommands of `hanzo` that run a coding agent session.
const HANZO_AGENT_SUBCOMMANDS: &[&str] = &[
    "dev",
    "agy",
    "antigravity",
    "claude",
    "codex",
    "cursor",
    "cursor-agent",
    "gemini",
    "opencode",
];

fn basename_lower(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    std::path::Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

/// Extracts the real executable basename and trailing argument tokens from
/// `args`, preserving macOS `.app/Contents/MacOS/<binary>` paths that contain
/// spaces (e.g. `Codex Computer Use.app/Contents/MacOS/SkyComputerUseService`)
/// so a directory word like `Codex` is never mistaken for `argv[0]`.
fn split_argv0<'a>(args: &'a str) -> (String, Vec<&'a str>) {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return (String::new(), Vec::new());
    }
    if trimmed.starts_with('/') {
        // Locate `/Contents/MacOS/` before any CLI flag token (` -`).
        let search_end = trimmed.find(" -").unwrap_or(trimmed.len());
        if let Some(pos) = trimmed[..search_end].find("/Contents/MacOS/") {
            let after = &trimmed[pos + "/Contents/MacOS/".len()..];
            let mut rest_tokens: Vec<&str> = after.split_whitespace().collect();
            if let Some(bin) = rest_tokens.first().copied() {
                // Handle bundle names with parenthesized suffixes like `Codex (Aperitif)`.
                let mut bin_end = 1usize;
                if rest_tokens.get(1).is_some_and(|t| t.starts_with('(')) {
                    while bin_end < rest_tokens.len() {
                        let tok = rest_tokens[bin_end];
                        bin_end += 1;
                        if tok.ends_with(')') {
                            break;
                        }
                    }
                    let full_bin = rest_tokens[..bin_end].join(" ").to_ascii_lowercase();
                    rest_tokens.drain(..bin_end);
                    return (full_bin, rest_tokens);
                }
                let base = basename_lower(bin);
                rest_tokens.remove(0);
                return (base, rest_tokens);
            }
        }
    }
    let mut tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let arg0 = tokens.first().map(|s| basename_lower(s)).unwrap_or_default();
    if !tokens.is_empty() {
        tokens.remove(0);
    }
    (arg0, tokens)
}

/// Extracts the script/entry token for a supported runtime (`node`, `bun`,
/// `deno`, `python`, `python3`, `uv`, `npx`), skipping only safe runtime flags
/// and returning `None` for inline evaluation (`-c`, `-e`, `--eval`).
fn runtime_entry_agent(runtime: &str, rest: &[&str]) -> Option<String> {
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        if tok == "--" {
            return rest.get(i + 1).and_then(|next| {
                let base = basename_lower(next);
                let stem = base
                    .strip_suffix(".js")
                    .or_else(|| base.strip_suffix(".mjs"))
                    .or_else(|| base.strip_suffix(".cjs"))
                    .or_else(|| base.strip_suffix(".ts"))
                    .or_else(|| base.strip_suffix(".py"))
                    .unwrap_or(&base);
                KNOWN_AGENT_BINS
                    .contains(&stem)
                    .then(|| stem.to_string())
            });
        }
        // Inline code flags are never coding-agent scripts.
        if matches!(tok, "-c" | "-e" | "--eval" | "-p" | "--print") {
            return None;
        }
        if tok.starts_with('-') {
            // Skip known value-bearing runtime flags.
            if matches!(
                tok,
                "-r" | "--require"
                    | "--import"
                    | "--loader"
                    | "--conditions"
                    | "-C"
                    | "--directory"
                    | "--package"
                    | "-W"
                    | "-X"
            ) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // For `uv run <bin>` / `uv tool run <bin>` / `uvx <bin>`, step past wrapper subcommands.
        if runtime == "uv" && matches!(tok, "run" | "tool" | "x") {
            i += 1;
            continue;
        }
        let base = basename_lower(tok);
        let stem = base
            .strip_suffix(".js")
            .or_else(|| base.strip_suffix(".mjs"))
            .or_else(|| base.strip_suffix(".cjs"))
            .or_else(|| base.strip_suffix(".ts"))
            .or_else(|| base.strip_suffix(".py"))
            .unwrap_or(&base);
        if KNOWN_AGENT_BINS.contains(&stem) {
            return Some(stem.to_string());
        }
        return None;
    }
    None
}

/// Detects whether `(comm, args)` is a local coding agent process and returns
/// its canonical agent name (e.g. `"agy"`, `"claude"`, `"codex"`, `"cursor-agent"`,
/// `"hanzo dev"`). Never matches `hanzo console`, `hanzod`, `hanzo-engine*`,
/// Electron/ChatGPT desktop helpers, Crashpad handlers, or interactive shells.
pub(crate) fn detect_agent_name(comm: &str, args: &str) -> Option<String> {
    let combined_low = format!("{comm} {args}").to_ascii_lowercase();

    // 1. Explicitly reject framework/helper/crashpad/UI-service processes.
    if combined_low.contains(".framework/")
        || combined_low.contains("/helpers/")
        || combined_low.contains("crashpad")
        || combined_low.contains("cursoruiviewservice")
        || combined_low.contains("skycomputeruseservice")
    {
        return None;
    }

    let raw_tokens: Vec<&str> = args.split_whitespace().collect();

    // 2. Explicitly reject Chromium/Electron helper flags.
    if raw_tokens.iter().any(|t| {
        matches!(
            t.to_ascii_lowercase().as_str(),
            "--type=renderer"
                | "--type=gpu-process"
                | "--type=utility"
                | "--type=zygote"
                | "--type=broker"
                | "--type=ppapi"
                | "--monitor-self"
        )
    }) {
        return None;
    }

    // 3. Explicitly reject ChatGPT desktop bundled background daemons.
    if combined_low.contains(".app/contents/resources/codex-cli/")
        && raw_tokens
            .iter()
            .any(|t| matches!(t.to_ascii_lowercase().as_str(), "app-server" | "exec-server"))
    {
        return None;
    }

    let (arg0_base, rest) = split_argv0(args);
    let exe_base = if !arg0_base.is_empty() {
        arg0_base
    } else {
        basename_lower(comm)
    };

    // 4. Reject interactive shells that merely reference `.claude/` or `.codex/` in arguments.
    let shell_name = exe_base.trim_start_matches('-');
    if SHELL_BINS.contains(&shell_name) {
        return None;
    }

    // 5. Direct executable basename match.
    if KNOWN_AGENT_BINS.contains(&exe_base.as_str()) {
        return Some(exe_base);
    }

    // 6. Supported script/package runtimes (`node`, `bun`, `deno`, `python`, `python3`, `uv`, `npx`).
    if AGENT_RUNTIMES.contains(&exe_base.as_str()) {
        return runtime_entry_agent(&exe_base, &rest);
    }

    // 7. `hanzo dev ...`, `hanzo agy ...`, `hanzo claude ...`, `hanzo codex ...`
    if exe_base == "hanzo" {
        let mut i = 0;
        while i < rest.len() {
            let tok = rest[i];
            if tok.starts_with('-') {
                // Skip `--flag value` pairs for known global value flags.
                if matches!(tok, "--as" | "--config" | "-c" | "--org" | "--network") {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            let sub = tok.to_ascii_lowercase();
            if HANZO_AGENT_SUBCOMMANDS.contains(&sub.as_str()) {
                return Some(format!("hanzo {sub}"));
            }
            break;
        }
    }

    None
}

/// Returns true if a token looks like a secret, credential, or opaque token
/// that must never appear in process detail strings.
fn looks_like_secret(val: &str) -> bool {
    let low = val.to_ascii_lowercase();
    if low.starts_with("sk-")
        || low.starts_with("hk-")
        || low.starts_with("aiza")
        || low.starts_with("ghp_")
        || low.starts_with("gho_")
        || low.starts_with("xox")
        || low.starts_with("eyj")
        || low.starts_with("bearer")
        || low.contains("api_key")
        || low.contains("api-key")
        || low.contains("secret")
        || low.contains("token")
        || low.contains("password")
    {
        return true;
    }
    // Reject long opaque strings with no spaces (likely keys/JWTs).
    val.len() > 48
}

/// Builds a strictly allowlisted, non-secret summary detail for a detected
/// local coding agent process. Stops scanning immediately at `--`, any prompt
/// flag (`-p`, `--prompt`, `--append-system-prompt`, `--system-prompt`, or `=`
/// forms), or any unexpected positional argument. Only long operational flags
/// (`--model`, `--mode`, `--resume`, `--dir`, `--cwd`, `--effort`) are read —
/// never short `-m`/`-C` that could collide with shell/git flags inside prompts.
fn safe_agent_detail(agent: &str, args: &str) -> String {
    let mut parts = vec![format!("agent={agent}")];
    let tokens: Vec<&str> = args.split_whitespace().collect();
    // Skip argv[0] (and script path for `node <script>` or subcommand for `hanzo <subcmd>`).
    let mut i = 1;
    if let Some(arg0) = tokens.first() {
        let b0 = basename_lower(arg0);
        if matches!(b0.as_str(), "node" | "bun" | "deno" | "python" | "python3") {
            i = 2;
        } else if b0 == "hanzo" {
            // Advance past leading global flags and the matched agent subcommand.
            while i < tokens.len() {
                let tok = tokens[i];
                if tok.starts_with('-') {
                    if matches!(tok, "--as" | "--config" | "-c" | "--org" | "--network") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                    break;
                }
            }
        }
    }

    while i < tokens.len() {
        let tok = tokens[i];
        // Stop completely at end-of-options or any prompt flag: everything after
        // may contain arbitrary multi-word prompt text.
        if tok == "--"
            || matches!(
                tok,
                "-p" | "--prompt" | "--append-system-prompt" | "--system-prompt"
            )
            || tok.starts_with("--append-system-prompt=")
            || tok.starts_with("--system-prompt=")
            || tok.starts_with("--prompt=")
            || tok.starts_with("-p=")
        {
            break;
        }
        // Skip secret/credential flags and their values.
        if matches!(
            tok,
            "--api-key" | "--token" | "--secret" | "--key" | "--bearer" | "--auth" | "--header" | "-H"
        ) {
            i += 2;
            continue;
        }
        if tok.starts_with("--api-key=")
            || tok.starts_with("--token=")
            || tok.starts_with("--secret=")
            || tok.starts_with("--key=")
            || tok.starts_with("--bearer=")
            || tok.starts_with("--auth=")
            || tok.starts_with("--header=")
        {
            i += 1;
            continue;
        }
        // A bare positional token starts prompt/task text: stop scanning.
        if !tok.starts_with('-') {
            break;
        }
        // Allowlist only benign long operational flags.
        let (flag, val_opt, step) = if let Some((f, v)) = tok.split_once('=') {
            (f, Some(v), 1)
        } else {
            (tok, tokens.get(i + 1).copied(), 2)
        };
        if let Some(val) = val_opt {
            if !val.starts_with('-') && !looks_like_secret(val) {
                match flag {
                    "--model" => {
                        parts.push(format!("model={}", truncate_safe(val, 28)));
                        i += step;
                        continue;
                    }
                    "--mode" => {
                        parts.push(format!("mode={}", truncate_safe(val, 16)));
                        i += step;
                        continue;
                    }
                    "--effort" => {
                        parts.push(format!("effort={}", truncate_safe(val, 16)));
                        i += step;
                        continue;
                    }
                    "--resume" => {
                        parts.push(format!("resume={}", truncate_safe(val, 20)));
                        i += step;
                        continue;
                    }
                    "--dir" | "--cwd" => {
                        let base = std::path::Path::new(val)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(val);
                        if !base.is_empty() && !looks_like_secret(base) {
                            parts.push(format!("dir={}", truncate_safe(base, 24)));
                        }
                        i += step;
                        continue;
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    truncate_safe(&parts.join(" "), 80)
}

/// Verifies `ps -p <pid> -o comm=,args=` output to guard against PID reuse
/// before sending `SIGTERM` to a local coding agent process.
pub(crate) fn verify_pid_is_agent_output(
    ps_output: &str,
    expected_agent: &str,
) -> Result<String, String> {
    let line = ps_output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| "process has already exited".to_string())?;
    let mut parts = line.split_whitespace();
    let comm = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    let args = if rest.is_empty() {
        comm.to_string()
    } else {
        rest.join(" ")
    };
    let detected = detect_agent_name(comm, &args).ok_or_else(|| {
        format!(
            "refusing to signal PID: live process `{}` is not a coding agent (possible PID reuse)",
            basename_lower(comm)
        )
    })?;
    if !expected_agent.trim().is_empty() && !detected.eq_ignore_ascii_case(expected_agent.trim()) {
        return Err(format!(
            "refusing to signal PID: expected `{expected_agent}` but found `{detected}` (possible PID reuse)"
        ));
    }
    Ok(detected)
}

/// Re-checks the live process table right before signaling a local agent PID.
pub(crate) fn verify_live_agent_pid(pid: u32, expected_agent: &str) -> Result<String, String> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm=,args="])
        .output()
        .map_err(|e| format!("failed to inspect pid {pid}: {e}"))?;
    if !out.status.success() {
        return Err(format!("pid {pid} is no longer running"));
    }
    verify_pid_is_agent_output(&String::from_utf8_lossy(&out.stdout), expected_agent)
}

fn truncate_safe(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

/// What the host processes add up to.
#[derive(Default)]
struct Tally {
    workloads: Vec<UnifiedWorkload>,
    agents: Vec<UnifiedWorkload>,
    standalone_legacy_plugins: Vec<String>,
    postgres_backends: usize,
    cloud_pids: Vec<(u32, String)>,
    /// By row of `pods`.
    pods: BTreeMap<usize, PodUse>,
    /// Pods no row names, by container id (or uid): the cluster could not be read.
    unresolved: BTreeMap<String, PodUse>,
}

fn tally_processes(hostname: &str, procs: &[Proc], pods: &[ResourceRow]) -> Tally {
    let index = PodIndex::new(pods);
    let mut t = Tally::default();
    for p in procs {
        if let Place::Pod { uid, container } = &p.place {
            let used = match index.resolve(uid.as_deref(), container.as_deref()) {
                Some(i) => t.pods.entry(i).or_default(),
                // With pods listed, an unnamed one is outside the listing's scope.
                None if !pods.is_empty() => continue,
                None => {
                    let id = container.as_deref().or(uid.as_deref()).unwrap_or("?");
                    t.unresolved
                        .entry(id.chars().take(12).collect())
                        .or_default()
                }
            };
            used.procs += 1;
            used.cpu += p.cpu;
            used.mem += p.mem;
            continue;
        }
        let (pid, ppid, cpu, mem) = (p.pid, p.ppid, p.cpu, p.mem);
        let (comm, args) = (p.comm.as_str(), p.args.as_str());
        let (arg0_base, arg_rest) = split_argv0(args);
        let comm_base = basename_lower(comm);
        let exe_base = if !arg0_base.is_empty() {
            arg0_base.as_str()
        } else {
            comm_base.as_str()
        };

        if comm == "postgres" || comm == "sqld" || matches!(exe_base, "postgres" | "sqld") {
            t.postgres_backends += 1;
            continue;
        }

        if comm == "cloud"
            || exe_base == "cloud"
            || exe_base == "hanzo-cloud"
            || args.starts_with("/cloud ")
            || args == "/cloud"
        {
            if let Some(p) = pid {
                t.cloud_pids.push((p, comm.to_string()));
            }
            t.workloads.push(UnifiedWorkload {
                name: "cloud".to_string(),
                runtime: WorkloadRuntime::Process,
                host: hostname.to_string(),
                pid,
                ppid,
                status: "Running".to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail: format!("process={exe_base}"),
                unhealthy: false,
            });
            continue;
        }

        // Detect external plugin child processes (comm == "3" in bwrap or matching plugin binary)
        if comm == "3" || EMBEDDED_IN_CLOUD_V851501.contains(&comm) {
            let plugin_name = if comm == "3" {
                args.split_whitespace().next().unwrap_or("plugin")
            } else {
                comm
            };
            let legacy = EMBEDDED_IN_CLOUD_V851501.contains(&plugin_name);
            if legacy {
                t.standalone_legacy_plugins
                    .push(format!("{plugin_name}(pid={})", pid.unwrap_or(0)));
            }
            t.workloads.push(UnifiedWorkload {
                name: plugin_name.to_string(),
                runtime: WorkloadRuntime::ExternalPlugin,
                host: hostname.to_string(),
                pid,
                ppid,
                status: if legacy { "LegacyExternal" } else { "Running" }.to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail: format!("ppid={}", ppid.unwrap_or(0)),
                unhealthy: legacy,
            });
            continue;
        }

        if matches!(
            exe_base,
            "hanzod"
                | "k3s-server"
                | "k3s"
                | "hanzo-ha-proxy"
                | "hanzo-gateway"
                | "hanzo-router"
                | "hanzo-bot"
                | "luxd"
                | "zood"
        ) || matches!(comm, "hanzod" | "k3s-server" | "k3s" | "hanzo-ha-proxy")
        {
            let svc_name = if matches!(
                comm,
                "hanzod" | "k3s-server" | "k3s" | "hanzo-ha-proxy"
            ) {
                comm.to_string()
            } else {
                exe_base.to_string()
            };
            t.workloads.push(UnifiedWorkload {
                name: svc_name.clone(),
                runtime: WorkloadRuntime::Systemd,
                host: hostname.to_string(),
                pid,
                ppid,
                status: "Running".to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail: format!("process={svc_name}"),
                unhealthy: cpu > 250.0,
            });
            continue;
        }

        // Local MCP servers & Hanzo software/apps (`hanzo-mcp`, `node .../hanzo-mcp`, `hanzo-edge`, `ollama`).
        let is_hanzo_mcp = exe_base == "hanzo-mcp"
            || (AGENT_RUNTIMES.contains(&exe_base)
                && arg_rest
                    .iter()
                    .take(4)
                    .any(|tok| basename_lower(tok).starts_with("hanzo-mcp")));
        if is_hanzo_mcp
            || matches!(
                exe_base,
                "hanzo-edge" | "hanzo-studio" | "hanzo-desktop" | "ollama"
            )
        {
            let app_name = if is_hanzo_mcp {
                "hanzo-mcp".to_string()
            } else {
                exe_base.to_string()
            };
            t.workloads.push(UnifiedWorkload {
                name: app_name.clone(),
                runtime: WorkloadRuntime::Process,
                host: hostname.to_string(),
                pid,
                ppid,
                status: "Running".to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail: format!("process={app_name}"),
                unhealthy: false,
            });
            continue;
        }

        if is_vm_monitor(comm) || is_vm_monitor(exe_base) {
            t.workloads.push(UnifiedWorkload {
                name: comm.to_string(),
                runtime: WorkloadRuntime::Vm,
                host: hostname.to_string(),
                pid,
                ppid,
                status: "Running".to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail: format!("process={comm}"),
                unhealthy: false,
            });
            continue;
        }

        let bin_name = args
            .split_whitespace()
            .next()
            .and_then(|bin| std::path::Path::new(bin).file_name())
            .and_then(|n| n.to_str());
        let is_hanzo_engine = comm.starts_with("hanzo-engine")
            || bin_name.is_some_and(|n| n.starts_with("hanzo-engine"));

        if is_hanzo_engine
            || comm.contains("llama")
            || comm.contains("mlx")
            || comm.contains("omlx")
            || comm.contains("vllm")
            || comm.contains("sglang")
            || comm == "engine"
            || args.contains("mlx_lm.server")
        {
            let display_name = if is_hanzo_engine {
                bin_name.unwrap_or(comm).to_string()
            } else {
                comm.to_string()
            };
            let detail = if is_hanzo_engine && !args.is_empty() {
                let mut parts = vec![format!("process={display_name}")];
                let tokens: Vec<&str> = args.split_whitespace().collect();
                for w in tokens.windows(2) {
                    if matches!(w[0], "--file" | "--served-model-name" | "--port" | "-m") {
                        parts.push(format!("{}={}", w[0].trim_start_matches('-'), w[1]));
                    }
                }
                parts.join(" ")
            } else {
                format!("process={comm}")
            };
            t.workloads.push(UnifiedWorkload {
                name: display_name,
                runtime: WorkloadRuntime::Inference,
                host: hostname.to_string(),
                pid,
                ppid,
                status: "Process present; serving unverified".to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail,
                unhealthy: false,
            });
            continue;
        }

        if let Some(agent_name) = detect_agent_name(comm, args) {
            let detail = safe_agent_detail(&agent_name, args);
            t.agents.push(UnifiedWorkload {
                name: agent_name,
                runtime: WorkloadRuntime::Agent,
                host: hostname.to_string(),
                pid,
                ppid,
                status: "Running".to_string(),
                cpu_pct: cpu,
                mem_pct: mem,
                detail,
                unhealthy: false,
            });
        }
    }
    t
}

pub fn collect_census(k8s_pods: &[ResourceRow]) -> CensusSnapshot {
    let hostname = hostname_local();
    let Tally {
        mut workloads,
        agents,
        standalone_legacy_plugins,
        postgres_backends,
        cloud_pids,
        pods: pod_use,
        unresolved,
    } = tally_processes(&hostname, &read_processes(Path::new("/proc")), k8s_pods);

    // 2. Summarize Hanzo SQL / Postgres backends as one Database workload entry (not 200 rows)
    if postgres_backends > 0 {
        workloads.push(UnifiedWorkload {
            name: "hanzo-sql (pg18)".to_string(),
            runtime: WorkloadRuntime::Database,
            host: hostname.clone(),
            pid: None,
            ppid: None,
            status: format!("{postgres_backends} backends"),
            cpu_pct: 0.0,
            mem_pct: 0.0,
            detail: if postgres_backends > 50 {
                "high process count; inspect actual connection ownership".to_string()
            } else {
                "process count only; pool health not measured".to_string()
            },
            unhealthy: postgres_backends > 50,
        });
    }

    // Health version alone cannot establish placement: external overrides are
    // supported, and the health endpoint may be forwarded from another host.
    // Until the authenticated runtime census is wired, placement is unverified.
    let (cloud_version, cloud_revision) = probe_local_cloud_health();
    let embedded_plugins: Vec<String> = Vec::new();

    // 4. Add Kubernetes Pods into unified workload census, each with the host
    // processes its cgroup holds.
    for (i, pod) in k8s_pods.iter().enumerate() {
        let used = pod_use.get(&i);
        workloads.push(UnifiedWorkload {
            name: format!("{}/{}", pod.namespace, pod.name),
            runtime: WorkloadRuntime::Pod,
            host: pod.node.clone(),
            pid: None,
            ppid: None,
            status: format!("{} ({})", pod.status, pod.ready),
            cpu_pct: used.map_or(0.0, |u| u.cpu),
            mem_pct: used.map_or(0.0, |u| u.mem),
            detail: match used {
                Some(u) => format!(
                    "restarts={} age={} procs={}",
                    pod.restarts, pod.age, u.procs
                ),
                None => format!("restarts={} age={}", pod.restarts, pod.age),
            },
            unhealthy: pod.unhealthy,
        });
    }
    // Pods the cluster could not name: still pods, never host processes.
    for (id, used) in unresolved {
        workloads.push(UnifiedWorkload {
            name: format!("pod/{id}"),
            runtime: WorkloadRuntime::Pod,
            host: hostname.clone(),
            pid: None,
            ppid: None,
            status: "Running (by cgroup)".to_string(),
            cpu_pct: used.cpu,
            mem_pct: used.mem,
            detail: format!("procs={} cluster unread", used.procs),
            unhealthy: false,
        });
    }

    let quasar_port_2380_open = tcp_open(2380);

    // 4b. Surface local hanzod control API, embedded etcd, MCP server, and
    // embedded consensus chains (Lux / Hanzo / Zoo / Pars / SPC) on Screen 1 & 4 Services.
    let probe_ports: [u16; 14] = [
        3690, 2379, 21549, 9630, 19630, 19640, 19641, 19642, 19643, 19644, 19645, 19646, 19647,
        19648,
    ];
    let open_ports: Vec<u16> = probe_ports
        .into_iter()
        .filter(|&port| tcp_open(port))
        .collect();
    enrich_local_stack_workloads(&hostname, &open_ports, &mut workloads);

    // 5. Correlated Incident & Anomaly Detection
    let mut anomalies = Vec::new();
    if cloud_version.is_some() || !cloud_pids.is_empty() {
        anomalies.push(Anomaly {
            severity: "INFO",
            code: "PLUGIN_CENSUS_UNVERIFIED",
            title: "Embedded plugin placement has not been verified".to_string(),
            evidence: "Cloud health version and process names do not establish runtime placement"
                .to_string(),
            remediation: "Read the authenticated runtime plugin census for each Cloud replica"
                .to_string(),
        });
    }
    if !standalone_legacy_plugins.is_empty() {
        anomalies.push(Anomaly {
            severity: "WARN",
            code: "LEGACY_EXTERNAL_PLUGIN",
            title: format!(
                "{} legacy standalone plugin(s) running outside /cloud",
                standalone_legacy_plugins.len()
            ),
            evidence: standalone_legacy_plugins.join(", "),
            remediation:
                "Roll Cloud >= v8.5.1501 in k3s (commerce/dns/skills embedded) and disable legacy hanzo-local-cloud.service"
                    .to_string(),
        });
    }
    if cloud_pids.len() > 1 {
        anomalies.push(Anomaly {
            severity: "WARN",
            code: "DUPLICATE_CLOUD_RUNTIME",
            title: format!("{} Cloud processes detected on {hostname}", cloud_pids.len()),
            evidence: cloud_pids
                .iter()
                .map(|(p, a)| format!("pid={p} ({})", a.chars().take(40).collect::<String>()))
                .collect::<Vec<_>>()
                .join("; "),
            remediation:
                "Identify runtime roles, listeners and authoritative data; drain only verified redundant instances after cutover".to_string(),
        });
    }
    if postgres_backends > 50 {
        anomalies.push(Anomaly {
            severity: "WARN",
            code: "EXCESS_SQL_POOLS",
            title: format!("{postgres_backends} Postgres/hanzo-sql backend processes on {hostname}"),
            evidence: "Process-name count only; verify actual pool owners and states with pg_stat_activity"
                .to_string(),
            remediation:
                "Consolidate control-plane plugins in-process (hanzo-inc/cloud#1220) and pool via hanzo-sql in k3s"
                    .to_string(),
        });
    }
    if !quasar_port_2380_open && !cloud_pids.is_empty() {
        anomalies.push(Anomaly {
            severity: "CRIT",
            code: "QUASAR_PEER_PORT_DOWN",
            title: "Quasar consensus peer port (:2380) is closed".to_string(),
            evidence: format!("{hostname}:2380 unreachable — risk of quorum loss"),
            remediation:
                "Inspect hanzod :2380 ownership, verify 2/3 Quasar quorum, and ensure hanzoai/node#39 async close fix is deployed"
                    .to_string(),
        });
    }
    for pod in k8s_pods.iter().filter(|p| p.unhealthy) {
        anomalies.push(Anomaly {
            severity: if pod.status.contains("CrashLoop") {
                "CRIT"
            } else {
                "WARN"
            },
            code: "UNHEALTHY_POD",
            title: format!(
                "Pod {}/{} is {} ({})",
                pod.namespace, pod.name, pod.status, pod.ready
            ),
            evidence: format!(
                "node={} restarts={} age={}",
                pod.node, pod.restarts, pod.age
            ),
            remediation: format!(
                "Run `hanzo console logs {} -n {} --previous` or press `L`/`d` in Workloads view",
                pod.name, pod.namespace
            ),
        });
    }

    CensusSnapshot {
        hostname,
        workloads,
        agents,
        embedded_plugins,
        standalone_legacy_plugins,
        postgres_backends,
        quasar_port_2380_open,
        cloud_version,
        cloud_revision,
        anomalies,
    }
}

pub(crate) fn hostname_local() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

fn tcp_open(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(60),
    )
    .is_ok()
}

/// Surfaces detected local embedded consensus chains (`Lux / Hanzo / Zoo / Pars / SPC`),
/// embedded `etcd` (`:2379`), `hanzod` control API (`:3690`), and `hanzo-mcp` (`:21549`)
/// into the unified workload list so Screen 1 and `4 Services` immediately reflect the
/// running software stack on this machine.
pub(crate) fn enrich_local_stack_workloads(
    hostname: &str,
    open_ports: &[u16],
    workloads: &mut Vec<UnifiedWorkload>,
) {
    let has = |p: u16| open_ports.contains(&p);

    // Enrich or add `hanzod` when its control API (:3690) is listening.
    if has(3690) {
        if let Some(h) = workloads.iter_mut().find(|w| w.name == "hanzod") {
            let mut tags = vec!["api=:3690".to_string()];
            if has(2379) {
                tags.push("etcd=:2379".to_string());
            }
            if has(19630) || has(9630) {
                let rpc = if has(19630) { 19630 } else { 9630 };
                tags.push(format!("rpc=:{rpc}"));
            }
            h.detail = tags.join(" ");
        } else {
            workloads.push(UnifiedWorkload {
                name: "hanzod".to_string(),
                runtime: WorkloadRuntime::Systemd,
                host: hostname.to_string(),
                pid: None,
                ppid: None,
                status: "Listening :3690".to_string(),
                cpu_pct: 0.0,
                mem_pct: 0.0,
                detail: if has(2379) {
                    "api=:3690 etcd=:2379".to_string()
                } else {
                    "api=:3690".to_string()
                },
                unhealthy: false,
            });
        }
    }

    // Embedded consensus chains: :19630 / :9630 JSON-RPC + :19640..=19648 chain ports.
    let mut chain_names: Vec<&'static str> = Vec::new();
    let mut chain_ports: Vec<String> = Vec::new();
    if has(19630) {
        chain_ports.push(":19630".to_string());
    } else if has(9630) {
        chain_ports.push(":9630".to_string());
    }
    for (port, label) in [
        (19640u16, "Lux"),
        (19642u16, "Hanzo"),
        (19644u16, "Zoo"),
        (19646u16, "Pars"),
        (19648u16, "SPC"),
    ] {
        if has(port) {
            chain_names.push(label);
            chain_ports.push(format!(":{port}"));
        }
    }
    for extra in [19641u16, 19643, 19645, 19647] {
        if has(extra) {
            chain_ports.push(format!(":{extra}"));
        }
    }
    if !chain_ports.is_empty() {
        let name = if chain_names.is_empty() {
            "chains (Lux/Hanzo/Zoo)".to_string()
        } else {
            format!("chains ({})", chain_names.join("/"))
        };
        workloads.push(UnifiedWorkload {
            name,
            runtime: WorkloadRuntime::Chain,
            host: hostname.to_string(),
            pid: None,
            ppid: None,
            status: "Listening".to_string(),
            cpu_pct: 0.0,
            mem_pct: 0.0,
            detail: format!("ports={}", chain_ports.join(",")),
            unhealthy: false,
        });
    }

    // Embedded etcd (:2379)
    if has(2379) && !workloads.iter().any(|w| w.name.contains("etcd")) {
        workloads.push(UnifiedWorkload {
            name: "etcd (embedded)".to_string(),
            runtime: WorkloadRuntime::Database,
            host: hostname.to_string(),
            pid: None,
            ppid: None,
            status: "Listening :2379".to_string(),
            cpu_pct: 0.0,
            mem_pct: 0.0,
            detail: "hanzod embedded kv".to_string(),
            unhealthy: false,
        });
    }

    // Local hanzo-mcp (:21549)
    if has(21549) {
        if let Some(m) = workloads.iter_mut().find(|w| w.name == "hanzo-mcp") {
            m.detail = "mcp=:21549".to_string();
        } else {
            workloads.push(UnifiedWorkload {
                name: "hanzo-mcp".to_string(),
                runtime: WorkloadRuntime::Process,
                host: hostname.to_string(),
                pid: None,
                ppid: None,
                status: "Listening :21549".to_string(),
                cpu_pct: 0.0,
                mem_pct: 0.0,
                detail: "mcp=:21549".to_string(),
                unhealthy: false,
            });
        }
    }
}

fn probe_local_cloud_health() -> (Option<String>, Option<String>) {
    for port in [8000u16, 8010u16] {
        if !tcp_open(port) {
            continue;
        }
        if let Ok(out) = Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "1",
                &format!("http://127.0.0.1:{port}/v1/health"),
            ])
            .output()
        {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let ver = v.get("version").and_then(|x| x.as_str()).map(String::from);
                let rev = v.get("revision").and_then(|x| x.as_str()).map(String::from);
                if ver.is_some() || rev.is_some() {
                    return (ver, rev);
                }
            }
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::console::providers::kubernetes::ResourceKind;

    const CLOUD_UID: &str = "cc6e6e95-b47a-436e-b16c-0d0a4579ecb3";
    const CLOUD_ID: &str = "5b9761a946f6d757e1143b369c52975966e398e10fa69b7990a1cca290c0d9ec";
    const ENGINE_UID: &str = "6182b552-c4d4-4911-939e-a005eed2a876";
    const ENGINE_ID: &str = "aab1dce7caca54c5bdf2b47afe45e2bf1d8a36b2f50f2a2397540e946b2fc206";

    fn pod(namespace: &str, name: &str, uid: &str, container: &str) -> ResourceRow {
        ResourceRow {
            kind: ResourceKind::Pods,
            namespace: namespace.into(),
            name: name.into(),
            ready: "1/1".into(),
            status: "Running".into(),
            restarts: 0,
            node: "dgx".into(),
            age: "1d".into(),
            detail: "10.42.0.1".into(),
            unhealthy: false,
            owner: String::new(),
            uid: uid.into(),
            containers: vec![container.into()],
        }
    }

    fn pods() -> Vec<ResourceRow> {
        vec![
            pod("hanzo", "hanzo-cloud-0", CLOUD_UID, CLOUD_ID),
            pod("hanzo", "hanzo-zen-0", ENGINE_UID, ENGINE_ID),
        ]
    }

    /// A `/proc` of fixture cgroup files, and the processes it places.
    fn host() -> (tempfile::TempDir, Vec<Proc>) {
        let kubelet = |uid: &str, id: &str| {
            let uid = uid.replace('-', "_");
            format!("0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod{uid}.slice/cri-containerd-{id}.scope\n")
        };
        let rows = [
            (
                1,
                0,
                "hanzod",
                "/home/z/.local/bin/hanzod",
                0.5,
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/hanzo.service\n"
                    .to_string(),
            ),
            (
                2,
                0,
                "k3s-server",
                "/usr/local/bin/k3s server",
                5.0,
                "0::/system.slice/k3s.service\n".to_string(),
            ),
            (
                10,
                9,
                "cloud",
                "/cloud -listen 0.0.0.0:8000",
                2.0,
                kubelet(CLOUD_UID, CLOUD_ID),
            ),
            (
                11,
                10,
                "engine",
                "engine",
                1.0,
                kubelet(CLOUD_UID, CLOUD_ID),
            ),
            (
                20,
                9,
                "engine",
                "/usr/bin/engine",
                40.0,
                kubelet(ENGINE_UID, ENGINE_ID),
            ),
            (21, 9, "sqld", "sqld", 0.1, kubelet(CLOUD_UID, CLOUD_ID)),
            (
                30,
                1,
                "engine",
                "engine --serve",
                90.0,
                "0::/system.slice/hanzo-engine.service\n".to_string(),
            ),
            (
                31,
                1,
                "sqld",
                "sqld",
                0.1,
                "0::/system.slice/sql.service\n".to_string(),
            ),
            (
                32,
                1,
                "cloud-hypervisor",
                "cloud-hypervisor --api-socket x",
                3.0,
                "0::/user.slice/vm.slice\n".to_string(),
            ),
            (
                40,
                9,
                "engine",
                "engine",
                1.0,
                kubelet("11111111-2222-3333-4444-555555555555", &"f".repeat(64)),
            ),
        ];
        let root = tempfile::tempdir().unwrap();
        let mut procs = Vec::new();
        for (pid, ppid, comm, args, cpu, cgroup) in rows {
            let dir = root.path().join(pid.to_string());
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("cgroup"), cgroup).unwrap();
            procs.push(Proc {
                pid: Some(pid),
                ppid: Some(ppid),
                cpu,
                mem: 0.1,
                comm: comm.into(),
                args: args.into(),
                place: cgroup::place_of(root.path(), pid),
            });
        }
        (root, procs)
    }

    fn named<'a>(t: &'a Tally, name: &str) -> Vec<&'a UnifiedWorkload> {
        t.workloads.iter().filter(|w| w.name == name).collect()
    }

    #[test]
    fn the_in_cluster_cloud_is_the_pods_not_a_host_process() {
        let (_root, procs) = host();
        let t = tally_processes("dgx", &procs, &pods());
        assert!(named(&t, "cloud").is_empty(), "no host `cloud` row");
        assert!(t.cloud_pids.is_empty(), "no duplicate-cloud evidence");
        let cloud = &t.pods[&0];
        assert_eq!(
            (cloud.procs, cloud.cpu),
            (3, 3.1),
            "cloud, its engine child and sqld"
        );
    }

    #[test]
    fn an_engine_in_a_pod_is_not_an_inference_worker() {
        let (_root, procs) = host();
        let t = tally_processes("dgx", &procs, &pods());
        let engines: Vec<_> = t
            .workloads
            .iter()
            .filter(|w| w.runtime == WorkloadRuntime::Inference)
            .collect();
        assert_eq!(engines.len(), 1, "only the host engine");
        assert_eq!(engines[0].pid, Some(30));
        assert_eq!(engines[0].status, "Process present; serving unverified");
        assert_eq!(t.pods[&1].procs, 1, "the zen pod's engine is the pod's");
    }

    #[test]
    fn a_pod_outside_the_listing_is_dropped_and_a_host_database_is_counted() {
        let (_root, procs) = host();
        let t = tally_processes("dgx", &procs, &pods());
        assert!(t.unresolved.is_empty());
        assert_eq!(t.pods.len(), 2, "pid 40 names no listed pod");
        assert_eq!(t.postgres_backends, 1, "pod sqld is not a host backend");
    }

    #[test]
    fn host_has_hanzod_k3s_and_the_vm() {
        let (_root, procs) = host();
        let t = tally_processes("dgx", &procs, &pods());
        let host: Vec<_> = t
            .workloads
            .iter()
            .map(|w| (w.name.as_str(), w.runtime))
            .collect();
        assert_eq!(
            host,
            vec![
                ("hanzod", WorkloadRuntime::Systemd),
                ("k3s-server", WorkloadRuntime::Systemd),
                ("engine", WorkloadRuntime::Inference),
                ("cloud-hypervisor", WorkloadRuntime::Vm),
            ]
        );
    }

    #[test]
    fn with_no_pods_listed_a_pod_process_is_still_a_pod() {
        let (_root, procs) = host();
        let t = tally_processes("dgx", &procs, &[]);
        assert!(named(&t, "cloud").is_empty());
        assert_eq!(
            t.unresolved.len(),
            3,
            "by container: cloud, zen, the unknown"
        );
        assert!(t
            .workloads
            .iter()
            .all(|w| w.runtime != WorkloadRuntime::Pod));
    }

    #[test]
    fn a_pod_is_found_by_uid_when_its_container_is_not_listed() {
        // The pause container carries the pod's uid but is in no containerStatuses.
        let mut p = pod("hanzo", "hanzo-cloud-0", CLOUD_UID, CLOUD_ID);
        p.containers.clear();
        let (_root, procs) = host();
        let t = tally_processes("dgx", &procs, &[p]);
        assert_eq!(t.pods[&0].procs, 3);
    }

    #[test]
    fn truncated_hanzo_engine_comm_is_detected_as_inference() {
        let procs = vec![Proc {
            pid: Some(920867),
            ppid: Some(1),
            comm: "hanzo-engine-1.".to_string(),
            args: "/home/z/.local/bin/hanzo-engine-1.7.122-e23afe035-rocm from-config --file /home/z/.config/hanzo/zen7-4model-evo.toml".to_string(),
            cpu: 12.5,
            mem: 1.3,
            place: Place::Host,
        }];
        let t = tally_processes("evo", &procs, &[]);
        let inf: Vec<_> = t
            .workloads
            .iter()
            .filter(|w| w.runtime == WorkloadRuntime::Inference)
            .collect();
        assert_eq!(inf.len(), 1);
        assert_eq!(inf[0].name, "hanzo-engine-1.7.122-e23afe035-rocm");
        assert!(inf[0].detail.contains("file=/home/z/.config/hanzo/zen7-4model-evo.toml"));
    }

    #[test]
    fn coding_agents_are_detected_and_prompts_or_secrets_are_redacted() {
        let procs = vec![
            Proc {
                pid: Some(1001),
                ppid: Some(1),
                comm: "/Applications/Antigravity.app/Contents/MacOS/agy".into(),
                args: "/Applications/Antigravity.app/Contents/MacOS/agy --model gemini-3 --append-system-prompt SECRET_WALL_OF_TEXT --api-key sk-secret123456".into(),
                cpu: 4.2,
                mem: 1.8,
                place: Place::Host,
            },
            Proc {
                pid: Some(1002),
                ppid: Some(1),
                comm: "node".into(),
                args: "node /opt/homebrew/bin/claude --model claude-opus -p SuperPrivatePrompt --token hk-live-secret999".into(),
                cpu: 2.1,
                mem: 0.9,
                place: Place::Host,
            },
            Proc {
                pid: Some(1003),
                ppid: Some(1),
                comm: "codex".into(),
                args: "codex --mode build --cwd /Users/z/work/hanzo/cli --prompt=DoNotLeakMe".into(),
                cpu: 1.5,
                mem: 0.6,
                place: Place::Host,
            },
            Proc {
                pid: Some(1004),
                ppid: Some(1),
                comm: "cursor-agent".into(),
                args: "cursor-agent --resume sess_42 --bearer eyJhbGciOiJIUzI1NiJ9.payload.sig".into(),
                cpu: 0.8,
                mem: 0.4,
                place: Place::Host,
            },
            Proc {
                pid: Some(1005),
                ppid: Some(1),
                comm: "hanzo".into(),
                args: "hanzo --as hanzo dev --model zen-7 -p private".into(),
                cpu: 0.5,
                mem: 0.3,
                place: Place::Host,
            },
            // `hanzo console` must NOT be misclassified as a coding agent!
            Proc {
                pid: Some(1006),
                ppid: Some(1),
                comm: "hanzo".into(),
                args: "hanzo console --all-namespaces".into(),
                cpu: 0.2,
                mem: 0.1,
                place: Place::Host,
            },
        ];
        let t = tally_processes("ra", &procs, &[]);
        // Coding agents must be strictly separated from running workloads/services!
        assert!(
            t.workloads.iter().all(|w| w.runtime != WorkloadRuntime::Agent),
            "coding agents must not appear in workloads: {:?}",
            t.workloads
        );
        let agents: Vec<_> = t.agents.iter().collect();
        let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["agy", "claude", "codex", "cursor-agent", "hanzo dev"]
        );
        for a in &agents {
            assert_eq!(a.status, "Running");
            assert_eq!(a.host, "ra");
            assert!(a.pid.is_some());
            for forbidden in [
                "SECRET_WALL_OF_TEXT",
                "sk-secret123456",
                "SuperPrivatePrompt",
                "hk-live-secret999",
                "DoNotLeakMe",
                "eyJhbGci",
                "private",
            ] {
                assert!(
                    !a.detail.contains(forbidden),
                    "secret/prompt {forbidden:?} leaked into detail: {:?}",
                    a.detail
                );
            }
        }
        assert!(agents[0].detail.contains("model=gemini-3"), "{}", agents[0].detail);
        assert!(agents[2].detail.contains("mode=build"), "{}", agents[2].detail);
        assert!(agents[2].detail.contains("dir=cli"), "{}", agents[2].detail);
        assert!(agents[3].detail.contains("resume=sess_42"), "{}", agents[3].detail);
    }

    #[test]
    fn safe_agent_detail_stops_at_prompt_flags_and_double_dash_never_leaking_embedded_flags() {
        let detail = safe_agent_detail(
            "claude",
            "claude -p Fix git -C /Users/z/work/nda-client and git commit -m acme_cve --dir /secret/path",
        );
        assert_eq!(detail, "agent=claude");
        assert!(!detail.contains("nda-client"), "{detail}");
        assert!(!detail.contains("acme_cve"), "{detail}");
        assert!(!detail.contains("secret"), "{detail}");

        let after_dash = safe_agent_detail(
            "codex",
            "codex --model zen-7 -- --dir /Users/z/work/nda-client --model secret-model",
        );
        assert_eq!(after_dash, "agent=codex model=zen-7");
        assert!(!after_dash.contains("nda-client"), "{after_dash}");
        assert!(!after_dash.contains("secret-model"), "{after_dash}");

        let positional = safe_agent_detail(
            "claude",
            "claude Fix bug in --cwd /Users/z/work/private-repo",
        );
        assert_eq!(positional, "agent=claude");
        assert!(!positional.contains("private-repo"), "{positional}");
    }

    #[test]
    fn verify_pid_is_agent_output_guards_against_pid_reuse_and_exit() {
        assert_eq!(
            verify_pid_is_agent_output("claude claude --model zen-7\n", "claude"),
            Ok("claude".to_string())
        );
        assert_eq!(
            verify_pid_is_agent_output(
                "/Applications/Antigravity.app/Contents/MacOS/agy /Applications/Antigravity.app/Contents/MacOS/agy\n",
                "agy"
            ),
            Ok("agy".to_string())
        );
        assert!(verify_pid_is_agent_output("", "claude").is_err());
        let reused = verify_pid_is_agent_output("vim vim /etc/hosts\n", "claude").unwrap_err();
        assert!(reused.contains("not a coding agent"), "{reused}");
        let wrong_agent =
            verify_pid_is_agent_output("codex codex --mode build\n", "claude").unwrap_err();
        assert!(wrong_agent.contains("expected `claude`"), "{wrong_agent}");
    }

    #[test]
    fn false_positive_desktop_helpers_crashpad_daemons_and_shells_are_rejected() {
        let false_positives = [
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Versions/A/Helpers/browser_crashpad_handler --database=/Users/z/Library/Application Support/Codex/Crashpad",
            ),
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Versions/A/Helpers/Codex (Aperitif).app/Contents/MacOS/Codex (Aperitif) --type=gpu-process",
            ),
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Versions/A/Helpers/Codex (Aperitif).app/Contents/MacOS/Codex (Aperitif) --type=utility",
            ),
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Versions/A/Helpers/Codex (Aperitif Renderer).app/Contents/MacOS/Codex (Aperitif Renderer) --type=renderer",
            ),
            (
                "/Users/z/.codex/",
                "/Users/z/.codex/computer-use/Codex Computer Use.app/Contents/MacOS/SkyComputerUseService",
            ),
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex --sandbox workspace-write app-server --listen stdio://",
            ),
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex --sandbox workspace-write exec-server --listen stdio://",
            ),
            (
                "/System/Library/",
                "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/CursorUIViewService.xpc/Contents/MacOS/CursorUIViewService",
            ),
            (
                "/bin/zsh",
                "zsh -c source /Users/z/.claude/shell-snapshots/snapshot-zsh-1234.sh && eval 'codex --help'",
            ),
            (
                "-bash",
                "-bash -c cat /Users/z/.codex/config.toml",
            ),
            (
                "python3",
                "python3 -c import codex; print('ok')",
            ),
            (
                "/Applications/Ch",
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT --monitor-self",
            ),
        ];

        for (comm, args) in false_positives {
            assert_eq!(
                detect_agent_name(comm, args),
                None,
                "false positive matched for comm={comm:?} args={args:?}"
            );
        }

        // Positive cases: real coding agent CLI sessions still match cleanly.
        let positives = [
            ("/opt/homebrew/bin/codex", "/opt/homebrew/bin/codex --mode build", "codex"),
            ("node", "node /opt/homebrew/bin/claude --model claude-opus", "claude"),
            ("/Applications/An", "/Applications/Antigravity.app/Contents/MacOS/agy --model gemini-3", "agy"),
            ("/Users/z/.local/", "/Users/z/.local/bin/opencode --cwd /Users/z/work", "opencode"),
            ("/opt/homebrew/bi", "/opt/homebrew/bin/gemini --model gemini-3", "gemini"),
            ("hanzo", "hanzo --as hanzo dev --model zen-7", "hanzo dev"),
            ("uv", "uv run codex --mode build", "codex"),
            ("npx", "npx -y @openai/codex --mode build", "codex"),
        ];

        for (comm, args, expected) in positives {
            assert_eq!(
                detect_agent_name(comm, args).as_deref(),
                Some(expected),
                "real agent failed to match for comm={comm:?} args={args:?}"
            );
        }
    }

    #[test]
    fn macos_hanzod_mcp_and_embedded_consensus_chains_are_surfaced() {
        let procs = vec![
            Proc {
                pid: Some(501),
                ppid: Some(1),
                comm: "/Users/z/.local/".into(),
                args: "/Users/z/.local/bin/hanzod --daemon".into(),
                cpu: 1.2,
                mem: 0.5,
                place: Place::Host,
            },
            Proc {
                pid: Some(502),
                ppid: Some(1),
                comm: "node".into(),
                args: "node /opt/homebrew/bin/hanzo-mcp --port 21549".into(),
                cpu: 0.4,
                mem: 0.2,
                place: Place::Host,
            },
        ];
        let mut t = tally_processes("ra", &procs, &[]);
        enrich_local_stack_workloads(
            "ra",
            &[3690, 2379, 21549, 19630, 19640, 19642, 19644],
            &mut t.workloads,
        );
        let names: Vec<(&str, WorkloadRuntime)> = t
            .workloads
            .iter()
            .map(|w| (w.name.as_str(), w.runtime))
            .collect();
        assert!(names.contains(&("hanzod", WorkloadRuntime::Systemd)), "{names:?}");
        assert!(names.contains(&("hanzo-mcp", WorkloadRuntime::Process)), "{names:?}");
        assert!(
            names.contains(&("chains (Lux/Hanzo/Zoo)", WorkloadRuntime::Chain)),
            "{names:?}"
        );
        assert!(
            names.contains(&("etcd (embedded)", WorkloadRuntime::Database)),
            "{names:?}"
        );
        let hanzod = t.workloads.iter().find(|w| w.name == "hanzod").unwrap();
        assert!(hanzod.detail.contains("api=:3690"), "{}", hanzod.detail);
        assert!(hanzod.detail.contains("etcd=:2379"), "{}", hanzod.detail);
    }
}
