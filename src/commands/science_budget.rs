//! Keep the dispatch plan separate from the worker policy and the returned activity.
//! These values are for reporting. Never write a projected limit into activity input.
use serde_json::{json, Value};

pub(super) const DEFAULT_WAIT_SECONDS: u64 = 600;

// hanzod daemon/src/tasks_worker/exec.rs and daemon/src/research/policy.rs.
// Only these handlers run the bounded research command.
fn worker_limit(kind: &str, input: Option<u64>) -> (Option<u64>, &'static str) {
    match kind {
        "hanzod.run" | "research.bench" | "research.tick" | "fn.run" => match input {
            None => (Some(600), "hanzod_default"),
            Some(n @ 1..=86_400) => (Some(n), "input"),
            Some(n) => (Some(n.clamp(1, 86_400)), "hanzod_clamp"),
        },
        _ => (None, "unknown"),
    }
}

#[derive(Clone, Copy)]
pub(super) struct Budget<'a> {
    kind: &'a str,
    requested: Option<u64>,
    wait: Option<u64>,
}

impl<'a> Budget<'a> {
    pub(super) fn new(
        kind: &'a str,
        requested: Option<u64>,
        wait: bool,
        wait_timeout: Option<u64>,
    ) -> Self {
        Self {
            kind: kind.trim(),
            requested,
            wait: wait.then(|| wait_timeout.unwrap_or(DEFAULT_WAIT_SECONDS).max(1)),
        }
    }

    pub(super) fn start_to_close(self) -> String {
        format!("{}s", self.requested.unwrap_or(1800).max(60))
    }

    pub(super) fn plan(self) -> Value {
        let (seconds, source) = worker_limit(self.kind, self.requested);
        json!({
            "requested_worker_seconds": self.requested,
            "planned_worker_seconds": seconds,
            "planned_worker_source": source,
            "requested_start_to_close": self.start_to_close(),
            "client_wait_timeout_seconds": self.wait,
        })
    }

    pub(super) fn description(self) -> String {
        let (worker, source) = worker_limit(self.kind, self.requested);
        let secs = |n: Option<u64>, missing: &str| {
            n.map(|s| format!("{s}s")).unwrap_or_else(|| missing.into())
        };
        format!(
            "Requested {}, planned worker {} ({source}), queue per attempt {}, client wait {}",
            secs(self.requested, "unspecified"),
            secs(worker, "unknown"),
            self.start_to_close(),
            secs(self.wait, "off")
        )
    }

    /// Only the returned activity can describe an existing execution. In particular,
    /// an omitted input does not mean the worker received a command with no limit.
    pub(super) fn annotate(self, row: &mut Value, recorded_kind: Option<&str>) {
        let Some(obj) = row.as_object_mut() else {
            return;
        };
        let input = obj.get("input").and_then(Value::as_object);
        let raw = input.and_then(|i| i.get("max_compute_seconds"));
        let seconds = raw.and_then(Value::as_u64);
        let (worker, source) = match (recorded_kind, input) {
            (Some(kind), Some(_)) if raw.is_none() || seconds.is_some() => {
                worker_limit(kind, seconds)
            }
            _ => (None, "unknown"),
        };
        let explicit = obj.get("worker_budget_seconds");
        let server = explicit.and_then(Value::as_u64).filter(|s| *s > 0);
        let (worker, source) = match (server, worker) {
            (Some(n), Some(limit)) if n != limit => (None, "conflict"),
            (Some(n), _) => (Some(n), "server"),
            (None, _) if explicit.is_some() => (None, "unknown"),
            _ => (worker, source),
        };
        let mut report = self.plan();
        report["recorded_input_seconds"] = json!(seconds);
        report["recorded_worker_seconds"] = json!(worker);
        report["recorded_worker_source"] = json!(source);
        report["recorded_start_to_close"] = json!(obj
            .get("startToCloseTimeout")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()
                && s.len() <= 48
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || b".smh".contains(&c))));
        report["worker_matches_plan"] = json!(worker
            .zip(report["planned_worker_seconds"].as_u64())
            .map(|(a, b)| a == b));
        obj.entry("worker_budget_seconds")
            .or_insert_with(|| json!(worker));
        obj.entry("client_wait_timeout_seconds")
            .or_insert_with(|| json!(self.wait));
        obj.insert("compute_budget".into(), report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_worker_queue_and_optional_wait() {
        let b = Budget::new("hanzod.run", None, false, Some(3600));
        assert_eq!(
            b.plan(),
            json!({
                "requested_worker_seconds": null,
                "planned_worker_seconds": 600,
                "planned_worker_source": "hanzod_default",
                "requested_start_to_close": "1800s",
                "client_wait_timeout_seconds": null
            })
        );
        assert!(b.description().contains("worker 600s"));
        assert!(b.description().contains("client wait off"));
        let b = Budget::new("research.bench", Some(25), true, None);
        assert_eq!(b.start_to_close(), "60s");
        assert_eq!(b.plan()["planned_worker_seconds"], 25);
        assert_eq!(b.plan()["client_wait_timeout_seconds"], 600);
        let b = Budget::new("research.tick", None, true, Some(7200));
        assert_eq!(b.plan()["client_wait_timeout_seconds"], 7200);
        assert_eq!(b.plan()["planned_worker_seconds"], 600);
    }

    #[test]
    fn only_bounded_handlers_inherit_the_worker_policy() {
        for kind in ["fn.run", "hanzod.run", "research.tick", "research.bench"] {
            let b = Budget::new(kind, Some(90000), false, None);
            assert_eq!(b.plan()["requested_worker_seconds"], 90000);
            assert_eq!(b.plan()["planned_worker_seconds"], 86400);
            assert_eq!(b.plan()["planned_worker_source"], "hanzod_clamp");
            assert_eq!(b.start_to_close(), "90000s");
        }
        for kind in ["research.evolve", "research.reproduce", ""] {
            let b = Budget::new(kind, None, false, None);
            assert!(b.plan()["planned_worker_seconds"].is_null());
            assert!(b.description().contains("worker unknown"));
        }
    }

    #[test]
    fn duplicate_request_never_replaces_the_original_budget() {
        let b = Budget::new("hanzod.run", Some(7200), true, Some(42));
        for (input, original, kind) in [
            (json!({}), 600, "hanzod_default"),
            (json!({"max_compute_seconds": 900}), 900, "input"),
        ] {
            let mut activity = json!({"input":input, "startToCloseTimeout":"1800s","client_wait_timeout_seconds":17});
            b.annotate(&mut activity, Some("hanzod.run"));
            assert_eq!(activity["input"], input);
            assert_eq!(activity["client_wait_timeout_seconds"], 17);
            let report = &activity["compute_budget"];
            assert_eq!(report["client_wait_timeout_seconds"], 42);
            assert_eq!(report["recorded_worker_seconds"], original);
            assert_eq!(report["recorded_worker_source"], kind);
            assert_eq!(report["worker_matches_plan"], false);
            assert_eq!(report["recorded_start_to_close"], "1800s");
            assert_eq!(report["requested_start_to_close"], "7200s");
        }
    }

    #[test]
    fn absent_or_unusable_evidence_is_unknown() {
        let b = Budget::new("hanzod.run", Some(7200), false, None);
        for mut row in [
            json!({}),
            json!({"input":null}),
            json!({"input":{"max_compute_seconds":"300"}}),
            json!({"input":{"max_compute_seconds":-1}}),
        ] {
            let original = row.clone();
            b.annotate(&mut row, Some("hanzod.run"));
            assert_eq!(row.get("input"), original.get("input"));
            assert!(row.get("startToCloseTimeout").is_none());
            assert!(row["worker_budget_seconds"].is_null());
            let report = &row["compute_budget"];
            assert_eq!(report["recorded_worker_source"], "unknown");
            assert!(report["recorded_worker_seconds"].is_null());
            assert!(report["worker_matches_plan"].is_null());
            assert!(report["recorded_start_to_close"].is_null());
        }
        let mut no_kind = json!({"input":{"max_compute_seconds":1800}});
        b.annotate(&mut no_kind, None);
        assert_eq!(no_kind["compute_budget"]["recorded_input_seconds"], 1800);
        assert!(no_kind["compute_budget"]["recorded_worker_seconds"].is_null());
    }

    #[test]
    fn conflicting_evidence_is_preserved_without_claiming_a_limit() {
        let mut row = json!({"worker_budget_seconds":1200,"input":{"max_compute_seconds":900}});
        Budget::new("research.bench", Some(3600), false, None)
            .annotate(&mut row, Some("research.bench"));
        assert_eq!(row["worker_budget_seconds"], 1200);
        let report = &row["compute_budget"];
        assert_eq!(report["recorded_input_seconds"], 900);
        assert_eq!(report["recorded_worker_source"], "conflict");
        assert!(report["recorded_worker_seconds"].is_null());
        assert_eq!(report["requested_worker_seconds"], 3600);
    }

    #[test]
    fn explicit_server_limit_needs_no_input_echo() {
        let mut row = json!({"worker_budget_seconds":900});
        Budget::new("research.bench", Some(900), false, None).annotate(&mut row, None);
        let report = &row["compute_budget"];
        assert_eq!(report["recorded_worker_seconds"], 900);
        assert_eq!(report["recorded_worker_source"], "server");
        assert_eq!(report["worker_matches_plan"], true);
        assert!(row.get("input").is_none());
    }
}
