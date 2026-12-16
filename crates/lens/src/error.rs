use crate::text::clean;

/// Why a document could not be previewed. Hostile input produces one of these,
/// never a panic or a hang. Messages can quote the document, so each is
/// cleaned of terminal control sequences when it is written.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", clean(&.0.to_string()))]
    Io(std::io::Error),
    /// The input, or something it expands to, is over a cap.
    #[error("too large: {}", clean(.0))]
    Limit(String),
    /// The bytes do not parse as the kind they claim to be.
    #[error("corrupt: {}", clean(.0))]
    Corrupt(String),
    /// A kind, or a feature, this build does not render.
    #[error("unsupported: {}", clean(.0))]
    Unsupported(String),
    /// A helper program is not installed.
    #[error("{} not found on PATH", clean(.0))]
    Missing(String),
    #[error("{} timed out", clean(.0))]
    Timeout(String),
}

/// Not `#[from]`: that would also make the cause its source, and a chain of
/// causes would print the same message twice.
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_io_error_is_not_its_own_cause() {
        let e = Error::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(std::error::Error::source(&e).is_none());
    }

    #[test]
    fn messages_cannot_carry_escapes() {
        let e = Error::Corrupt("bad \x1b]0;x\x07name".into());
        assert_eq!(e.to_string(), "corrupt: bad name");
    }
}
