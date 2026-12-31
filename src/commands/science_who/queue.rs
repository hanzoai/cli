//! A projection of the authenticated Cloud GPU queue. This view never joins a
//! queue target to a machine name, research run, or local process.

use crate::commands::gpu::{classify, GpuJob, State};
use crate::runtime::jobs::LEGACY_GPU_NAMESPACE;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueView {
    /// None means the queue read failed or was unavailable, even if other reads succeeded.
    pub queue_counts: Option<QueueCounts>,
    /// All recognized, nonterminal rows, including waiting work.
    pub active_jobs: Vec<QueueJobView>,
    /// Bounded terminal history in the order Cloud returned it.
    pub recent_jobs: Vec<QueueJobView>,
    /// States we cannot safely classify as active or terminal.
    pub unknown_jobs: Vec<QueueJobView>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueCounts {
    pub total: usize,
    pub reported_running: usize,
    pub waiting: usize,
    /// Subset of waiting work still stored under its pre-cutover identity.
    #[serde(default)]
    pub legacy_waiting: usize,
    pub paused: usize,
    pub stalled: usize,
    pub terminal: usize,
    pub unknown: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueJobView {
    pub id: String,
    pub namespace: Option<String>,
    pub run_id: Option<String>,
    pub attempt: Option<u64>,
    pub status: String,
    pub gpu: Option<String>,
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoo_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

fn present(s: String) -> Option<String> {
    (!s.trim().is_empty()).then_some(s)
}

pub(super) fn project(jobs: Vec<GpuJob>, limit: usize) -> QueueView {
    let mut view = QueueView::default();
    let mut counts = QueueCounts {
        total: jobs.len(),
        ..QueueCounts::default()
    };
    for job in jobs {
        let status = job.status.trim().to_ascii_lowercase();
        let state = classify(&status);
        let rows = match state {
            State::Running => {
                counts.reported_running += 1;
                &mut view.active_jobs
            }
            State::Waiting => {
                counts.waiting += 1;
                if job.namespace == LEGACY_GPU_NAMESPACE {
                    counts.legacy_waiting += 1;
                }
                &mut view.active_jobs
            }
            State::Paused => {
                counts.paused += 1;
                &mut view.active_jobs
            }
            State::Stalled => {
                counts.stalled += 1;
                &mut view.active_jobs
            }
            State::Terminal => {
                counts.terminal += 1;
                if view.recent_jobs.len() >= limit {
                    continue;
                }
                &mut view.recent_jobs
            }
            State::Unknown => {
                counts.unknown += 1;
                &mut view.unknown_jobs
            }
        };
        // Cloud can retain a worker label after deferral. It is neither a
        // current claim on a queued job nor a substitute for the target.
        let worker = match state {
            State::Running => present(job.worker),
            _ => None,
        };
        rows.push(QueueJobView {
            id: job.id,
            namespace: present(job.namespace),
            run_id: present(job.run_id),
            attempt: job.attempt,
            status: present(status).unwrap_or_else(|| "unknown".into()),
            gpu: present(job.gpu),
            device: present(job.device),
            gpu_index: job.gpu_index,
            zoo_family: present(job.zoo_family),
            worker,
        });
    }
    view.queue_counts = Some(counts);
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::gpu::GpuQueueStatus;

    #[test]
    fn cloud_states_do_not_conflate_waiting_running_or_unknown() {
        for (status, expected) in [
            (GpuQueueStatus::Queued, State::Waiting),
            (GpuQueueStatus::Running, State::Running),
            (GpuQueueStatus::Stalled, State::Stalled),
            (GpuQueueStatus::Completed, State::Terminal),
            (GpuQueueStatus::Failed, State::Terminal),
            (GpuQueueStatus::Canceled, State::Terminal),
        ] {
            assert_eq!(classify(status.as_str()), expected);
        }
        assert_eq!(classify("paused"), State::Paused);
        assert_eq!(classify("scheduled"), State::Waiting);
        assert_eq!(classify("timed_out"), State::Terminal);
        assert_eq!(classify(""), State::Unknown);
        assert_eq!(classify("unknown"), State::Unknown);
    }

    #[test]
    fn legacy_waiting_is_a_subset_and_never_a_second_total() {
        let rows = [
            ("gpu", "queued"),
            (LEGACY_GPU_NAMESPACE, "queued"),
            (LEGACY_GPU_NAMESPACE, "scheduled"),
            (LEGACY_GPU_NAMESPACE, "running"),
            (LEGACY_GPU_NAMESPACE, "failed"),
            (LEGACY_GPU_NAMESPACE, "paused"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (namespace, status))| GpuJob {
            id: i.to_string(),
            namespace: namespace.into(),
            status: status.into(),
            ..GpuJob::default()
        })
        .collect();
        let q = project(rows, 0);
        let counts = q.queue_counts.unwrap();
        assert_eq!(
            (counts.total, counts.waiting, counts.legacy_waiting),
            (6, 3, 2)
        );
        assert_eq!(q.active_jobs.len(), 5);
        assert_eq!(counts.reported_running, 1);
        assert_eq!(counts.paused, 1);
        assert_eq!(counts.terminal, 1);
        assert_eq!(serde_json::to_value(counts).unwrap()["legacy_waiting"], 2);
    }

    #[test]
    fn unavailable_is_not_an_observed_empty_queue() {
        assert!(QueueView::default().queue_counts.is_none());
        let empty = project(Vec::new(), 0);
        assert_eq!(empty.queue_counts.unwrap().total, 0);
    }
}
