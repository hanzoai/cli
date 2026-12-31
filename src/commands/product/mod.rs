//! Cloud calls shared by the hand-written commands and [`crate::commands::door`].

mod dispatch;
pub(crate) use dispatch::*;

#[cfg(test)]
mod tests;

/// A non-2xx HTTP status returned by the cloud API. 4xx responses are normal
/// user, auth, or validation refusals; 5xx responses are upstream server/gateway
/// faults already tracked server-side. Neither is a CLI client crash.
#[derive(Debug)]
pub struct HttpStatusError {
    pub path: String,
    pub status: u16,
    pub detail: String,
    pub hint: Option<&'static str>,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A 401 is the identity signed out, not the gateway's sentence.
        if self.status == 401 {
            return f.write_str(SIGNED_OUT_HINT);
        }
        write!(f, "{} -> {}: {}", self.path, self.status, self.detail)?;
        if let Some(hint) = self.hint {
            write!(f, " — {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpStatusError {}

/// Extract the underlying [`HttpStatusError`] from an `anyhow::Error`, even
/// when wrapped with `.context(...)`.
pub(crate) fn http_status_error(err: &anyhow::Error) -> Option<&HttpStatusError> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<HttpStatusError>())
}

/// How an answer is printed: a table or JSON. One formatter serves every generated command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Table,
    Json,
}
