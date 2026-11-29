//! One-command local provisioning: a versioned blueprint, a plan derived from
//! it, and a journaled apply that resumes, repairs and rolls back
//! (hanzoai/cli#109, against the contract hanzoai/hips#33 states).
//!
//! THE BLUEPRINT IS THE DESIRED STATE, and its digest is the idempotency key.
//! Everything `hanzo up` was asked for — mode, shape, image, issuer, project —
//! is one value, canonicalized (keys sorted at every depth) and hashed. Two
//! invocations that ask for the same thing carry the same key; anything else
//! is a new apply.
//!
//! THE JOURNAL IS THE PROGRESS, written after every transition with an atomic
//! rename, in `~/.hanzo/lifecycle/apply.json`:
//! - a step recorded `done` under the SAME key whose observation still holds is
//!   skipped, so a repeated `hanzo up` acts on nothing and creates nothing twice;
//! - a step `done` whose observation no longer holds is acted on again — that
//!   is the repair;
//! - a process killed mid-step leaves it `running`, and the next `hanzo up` with
//!   the same key resumes from it, never from the start;
//! - each act is the existing idempotent command (`up::up`, `engine::up`, the app
//!   deploy), so re-running a half-done one converges instead of duplicating.
//!
//! ROLLBACK is applying the last blueprint that completed, through the same
//! apply. It changes what runs, never what is stored: no step deletes data.
//! Destroying state is `hanzo reset`, and only that.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::future::Future;
use std::path::{Path, PathBuf};

/// The schema this blueprint is written in. A journal in any other schema is
/// not read as progress (it is replaced, and says so).
pub const SCHEMA: &str = "hanzo.ai/runtime-blueprint/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blueprint {
    pub schema: String,
    /// The CLI release that resolved this blueprint.
    pub hanzo: String,
    /// The pinned `hanzo-vm` release and the k3s checkpoint built from it.
    pub vm: String,
    pub checkpoint: String,
    /// `full`, `cloud-only` or `ai-only`.
    pub mode: String,
    pub native: bool,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub cloud: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iam_issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_base_url: Option<String>,
    pub strict_registry: bool,
    /// The registered app (slug) this blueprint deploys, when `full` ran in a
    /// project directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

/// One unit of the plan. `after` names the steps it depends on; the order of
/// [`Blueprint::steps`] already satisfies it, and a test holds that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub id: String,
    pub after: Vec<String>,
    pub does: String,
}

impl Blueprint {
    /// `sha256:<hex>` over the canonical JSON — the idempotency key.
    pub fn digest(&self) -> String {
        let v = serde_json::to_value(self).expect("a blueprint always serializes");
        let mut h = Sha256::new();
        h.update(canonical(&v).as_bytes());
        format!("sha256:{:x}", h.finalize())
    }

    pub fn steps(&self) -> Vec<Step> {
        let step = |id: &str, after: &[&str], does: String| Step {
            id: id.to_string(),
            after: after.iter().map(|s| s.to_string()).collect(),
            does,
        };
        let runtime = if self.native {
            "host k3s (adopted, never installed)".to_string()
        } else {
            format!("hanzo-vm {} k3s runtime", self.vm)
        };
        let mut steps = Vec::new();
        if self.mode == "ai-only" {
            if self.native {
                steps.push(step("runtime", &[], runtime));
            }
            steps.push(step("engine", &[], "local AI engine and router".into()));
            return steps;
        }
        steps.push(step(
            "cloud",
            &[],
            format!(
                "{runtime}, then Cloud ({}) until its Deployment is ready",
                self.cloud
            ),
        ));
        if let Some(app) = &self.app {
            steps.push(Step {
                id: format!("app:{app}"),
                after: vec!["cloud".into()],
                does: format!("deploy or start the app `{app}` from this directory"),
            });
        }
        steps
    }
}

/// JSON with object keys sorted at every depth and no insignificant
/// whitespace: the same value always yields the same bytes, whatever order
/// the fields were written or read in.
pub fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let body: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&m[k])))
                .collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub status: Status,
    /// Seconds since the epoch of the last transition.
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub key: String,
    pub blueprint: Blueprint,
    pub steps: Vec<Entry>,
    /// The last blueprint whose every step completed — what `rollback` applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_good: Option<Blueprint>,
}

impl Journal {
    fn fresh(bp: &Blueprint, last_good: Option<Blueprint>) -> Journal {
        Journal {
            key: bp.digest(),
            blueprint: bp.clone(),
            steps: bp
                .steps()
                .into_iter()
                .map(|s| Entry {
                    id: s.id,
                    status: Status::Pending,
                    at: now(),
                    error: None,
                })
                .collect(),
            last_good,
        }
    }

    pub fn complete(&self) -> bool {
        self.steps.iter().all(|e| e.status == Status::Done)
    }

    fn entry(&mut self, id: &str) -> &mut Entry {
        let i = self
            .steps
            .iter()
            .position(|e| e.id == id)
            .expect("journal entries are made from the same steps");
        &mut self.steps[i]
    }

    pub fn load(path: &Path) -> Result<Option<Journal>> {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let j: Journal = serde_json::from_str(&raw)
            .with_context(|| format!("{} is not a provisioning journal", path.display()))?;
        if j.blueprint.schema != SCHEMA {
            return Ok(None);
        }
        Ok(Some(j))
    }

    /// Write-then-rename, so a crash leaves the previous journal or this one,
    /// never half of either.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }
}

/// What an apply needs from the world: whether a step holds now, and how to
/// make it hold. `act` must be idempotent — it is re-run on resume and repair.
pub trait Executor {
    fn observe(&mut self, step: &str) -> impl Future<Output = bool>;
    fn act(&mut self, step: &str) -> impl Future<Output = Result<()>>;
    /// What an act that left its step not ready says about it.
    fn not_ready(&self, step: &str) -> String {
        format!("`{step}` was applied but is not ready")
    }
}

/// What happened to a step, reported as it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Done under this key and still holds: not touched.
    Satisfied(String),
    /// Being acted on (`resumed` when an earlier run left it unfinished).
    Applying {
        step: String,
        resumed: bool,
    },
    Done(String),
    Failed {
        step: String,
        error: String,
    },
}

/// Bring the world to `bp`, one step at a time, journaling each transition.
pub async fn apply<E: Executor>(
    bp: &Blueprint,
    path: &Path,
    exec: &mut E,
    mut report: impl FnMut(&Progress),
) -> Result<Journal> {
    let key = bp.digest();
    let mut j = match Journal::load(path)? {
        Some(prior) if prior.key == key => prior,
        Some(prior) => {
            let last_good = if prior.complete() {
                Some(prior.blueprint)
            } else {
                prior.last_good
            };
            Journal::fresh(bp, last_good)
        }
        None => Journal::fresh(bp, None),
    };
    j.save(path)?;

    for step in bp.steps() {
        let prior = j.entry(&step.id).status;
        if prior == Status::Done && exec.observe(&step.id).await {
            report(&Progress::Satisfied(step.id.clone()));
            continue;
        }
        report(&Progress::Applying {
            step: step.id.clone(),
            resumed: matches!(prior, Status::Running | Status::Failed),
        });
        set(&mut j, &step.id, Status::Running, None);
        j.save(path)?;

        let outcome = match exec.act(&step.id).await {
            Ok(()) if exec.observe(&step.id).await => Ok(()),
            Ok(()) => Err(anyhow!(exec.not_ready(&step.id))),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(()) => {
                set(&mut j, &step.id, Status::Done, None);
                j.save(path)?;
                report(&Progress::Done(step.id.clone()));
            }
            Err(e) => {
                let error = format!("{e:#}");
                set(&mut j, &step.id, Status::Failed, Some(error.clone()));
                j.save(path)?;
                report(&Progress::Failed {
                    step: step.id.clone(),
                    error: error.clone(),
                });
                let undo = if j.last_good.is_some() {
                    "; `hanzo up rollback` returns to the last blueprint that completed"
                } else {
                    ""
                };
                bail!(
                    "step `{}` failed: {error}\n  progress is saved: run the same `hanzo up` again \
                     to resume from this step{undo}",
                    step.id
                );
            }
        }
    }
    Ok(j)
}

fn set(j: &mut Journal, id: &str, status: Status, error: Option<String>) {
    let e = j.entry(id);
    e.status = status;
    e.error = error;
    e.at = now();
}

/// The blueprint `hanzo up rollback` applies.
pub fn rollback_target(path: &Path) -> Result<Blueprint> {
    let j = Journal::load(path)?
        .ok_or_else(|| anyhow!("nothing to roll back: no `hanzo up` has been applied here"))?;
    j.last_good.ok_or_else(|| {
        anyhow!(
            "nothing to roll back to: no earlier blueprint completed on this machine \
             (`hanzo down` stops workloads, `hanzo stop` stops the runtime)"
        )
    })
}

/// One apply at a time on a machine. A second `hanzo up` while one is applying
/// is refused rather than queued behind it or run beside it.
pub struct ApplyLock(#[allow(dead_code)] std::fs::File);

impl ApplyLock {
    pub fn take(path: &Path) -> Result<ApplyLock> {
        let lock = path.with_extension("lock");
        if let Some(dir) = lock.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock)
            .with_context(|| format!("opening {}", lock.display()))?;
        match f.try_lock() {
            Ok(()) => Ok(ApplyLock(f)),
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "another `hanzo up` is applying on this machine ({}); wait for it to finish",
                lock.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("locking {}", lock.display()))
            }
        }
    }
}

pub fn journal_path() -> Result<PathBuf> {
    Ok(super::project::lifecycle_dir()?.join("apply.json"))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
