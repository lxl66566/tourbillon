//! Harness error type (DESIGN section 12). No anyhow, no panics on user input.

use std::fmt;

/// Harness error; `Display` is the user-facing message.
#[derive(Debug)]
pub enum Error {
    /// CLI usage error; exit code 2.
    Usage(String),
    /// IO failure; hard error only on measurement-critical paths.
    Io(std::io::Error),
    /// History or cache problem.
    History(String),
    /// Comparison cannot run or resolve (ambiguous fingerprint, missing baseline).
    Compare(String),
    /// Worker subprocess failure (crash, read timeout).
    Worker(String),
    /// Worker protocol version mismatch (DESIGN section 5.1): the caller
    /// falls back to a loaded comparison instead of aborting.
    Protocol(String),
    /// Invalid measurement configuration (programmatic misuse of the
    /// engine API; the CLI validates its own parse).
    Config(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(msg) => write!(f, "usage error: {msg} (see --help)"),
            Error::Io(err) => write!(f, "io error: {err}"),
            Error::History(msg) => write!(f, "history error: {msg}"),
            Error::Compare(msg) => write!(f, "comparison error: {msg}"),
            Error::Worker(msg) => write!(f, "worker error: {msg}"),
            Error::Protocol(msg) => write!(f, "protocol error: {msg}"),
            Error::Config(msg) => write!(f, "invalid measure config: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Error::Io(err)
    }
}
