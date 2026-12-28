//! Follow authorized Zoo catalog changes across connection rotations.
use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hanzo_client::{zoo_types::ZooStreamQuery, Error, Http, ZooClient};

use super::zoo_render::render_sse_event;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_SECONDS: [u64; 5] = [1, 2, 4, 8, 16];

/// Normal server rotations follow five minutes of service. A snapshot alone
/// cannot reset the budget, or a snapshot/EOF loop would retry forever.
#[derive(Default)]
struct Recovery(usize);

impl Recovery {
    fn after(&mut self, failure: &Error, live: Option<Duration>) -> Option<Duration> {
        match failure {
            Error::Wire { url, .. } if url == "/v1/zoo/stream" => {}
            Error::Api {
                status: 408 | 502 | 503 | 504,
                ..
            } => {}
            _ => return None,
        }
        if live.is_some_and(|d| d >= Duration::from_secs(75)) {
            self.0 = 0;
        }
        let delay = *RETRY_SECONDS.get(self.0)?;
        self.0 += 1;
        Some(Duration::from_secs(delay))
    }
}

pub(super) async fn stream_to_writer(
    mut client: ZooClient<Http>,
    reopen: impl Fn() -> Result<ZooClient<Http>>,
    query: &ZooStreamQuery,
    as_json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let watch = async {
        let mut recovery = Recovery::default();
        loop {
            let mut written = Ok(());
            let mut authorized = None;
            let stream = client
                .stream_events(query, CONNECT_TIMEOUT, |event| {
                    if event.event == "snapshot" {
                        authorized = Some(Instant::now());
                    }
                    written = writeln!(out, "{}", render_sse_event(&event, as_json))
                        .and_then(|_| out.flush());
                    written.is_ok()
                })
                .await;
            written.context("writing Zoo events")?;
            let Err(error) = stream else {
                bail!("Zoo stream stopped unexpectedly");
            };
            let Some(delay) = recovery.after(&error, authorized.map(|t| t.elapsed())) else {
                return Err(anyhow::Error::new(error).context("Zoo watch interrupted"));
            };
            eprintln!(
                "Zoo stream interrupted. Requesting a fresh catalog snapshot in {}s.",
                delay.as_secs()
            );
            tokio::time::sleep(delay).await;
            // Use the same IAM session and organization on every reconnect.
            // The CLI's existing credential source handles rotation and revocation.
            client = reopen()?;
        }
    };
    tokio::select! {
        stopped = tokio::signal::ctrl_c() => stopped.context("listening for interrupt"),
        result = watch => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stable_sessions_reset_the_retry_budget() {
        let eof = Error::Wire {
            url: "/v1/zoo/stream".into(),
            cause: "ended".into(),
        };
        let mut recovery = Recovery::default();
        for seconds in RETRY_SECONDS {
            assert_eq!(
                recovery.after(&eof, Some(Duration::ZERO)),
                Some(Duration::from_secs(seconds))
            );
        }
        assert_eq!(recovery.after(&eof, None), None);
        assert_eq!(
            recovery.after(&eof, Some(Duration::from_secs(300))),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn refusals_are_not_retried() {
        for status in [400, 401, 403, 404, 429] {
            let err = Error::Api {
                status,
                body: serde_json::Value::Null,
            };
            assert_eq!(Recovery::default().after(&err, None), None);
        }
        let missing = Error::Wire {
            url: "/v1/zoo".into(),
            cause: "sign-in required".into(),
        };
        assert_eq!(Recovery::default().after(&missing, None), None);
    }
}
