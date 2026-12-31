//! Apply the same GPU command policy to discovery, parsing and dispatch.

use super::Op;

impl Op {
    pub(crate) fn gpu_refusal(&self) -> Option<&'static str> {
        refusal(self.method, self.path)
    }
}

fn refusal(method: &str, path: &str) -> Option<&'static str> {
    // New jobs go through Science, including when a refreshed catalog exposes
    // the compute app's submission operation to other services.
    if method == "POST"
        && matches!(
            path,
            "/v1/gpus/runs" | "/v1/gpus/run" | "/v1/gpus/{id}/run" | "/v1/compute/fleet/jobs"
        )
    {
        return Some("Submit managed GPU work with `hanzo science dispatch` or `hanzo gpu run`");
    }
    // A catalog pinned before the runs migration may still advertise these
    // paths. Never replay a control against a different execution.
    if matches!(path, "/v1/gpus/queue" | "/v1/compute/fleet/jobs")
        || path.starts_with("/v1/gpus/queue/")
        || path.starts_with("/v1/compute/fleet/jobs/")
    {
        return Some("Retired GPU route. Inspect current runs with `hanzo gpu queue`");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::refusal;

    #[test]
    fn only_science_can_submit_managed_work() {
        for path in [
            "/v1/gpus/runs",
            "/v1/gpus/run",
            "/v1/gpus/{id}/run",
            "/v1/compute/fleet/jobs",
        ] {
            assert!(refusal("POST", path).unwrap().contains("science dispatch"));
        }
        for (method, path) in [
            ("POST", "/v1/science/runs"),
            ("GET", "/v1/gpus/runs"),
            ("GET", "/v1/gpus/runs/{id}"),
            ("POST", "/v1/gpus/runs/{id}/cancel"),
            ("POST", "/v1/gpus/runs/{id}/claim"),
            ("POST", "/v1/gpus/runs/{id}/renew"),
            ("POST", "/v1/gpus/runs/{id}/complete"),
        ] {
            assert_eq!(refusal(method, path), None);
        }
    }
}
