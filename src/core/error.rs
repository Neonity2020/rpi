//! Error type shared by every layer.
//!
//! `rpi` deliberately keeps one flat error enum instead of a `thiserror`
//! hierarchy: the CLI only ever prints the message, and every subsystem has a
//! single obvious failure mode.

use std::fmt;

/// Convenient result alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Every failure the agent can surface to the user.
#[derive(Debug)]
pub enum Error {
    /// Filesystem failure (tool I/O, config, session files).
    Io(std::io::Error),
    /// Malformed or unexpected JSON (provider payloads, session lines).
    Json(serde_json::Error),
    /// Transport-level failure or non-2xx HTTP status.
    Http(String),
    /// Retryable HTTP/transport failure (429/5xx, reset, timeout).
    TransientHttp {
        message: String,
        retry_after: Option<std::time::Duration>,
    },
    /// Invalid or missing configuration.
    Config(String),
    /// Provider returned an error / an unusable stream.
    Provider(String),
    /// A tool could not complete.
    Tool(String),
    /// Session persistence failure.
    Session(String),
    /// The user interrupted the current turn (Ctrl+C).
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Json(e) => write!(f, "json error: {e}"),
            Error::Http(m) | Error::TransientHttp { message: m, .. } => {
                write!(f, "http error: {m}")
            }
            Error::Config(m) => write!(f, "config error: {m}"),
            Error::Provider(m) => write!(f, "provider error: {m}"),
            Error::Tool(m) => write!(f, "tool error: {m}"),
            Error::Session(m) => write!(f, "session error: {m}"),
            Error::Cancelled => write!(f, "interrupted by the user"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        Error::Http(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

/// Truncate free-form text for inclusion in a one-line error message.
pub fn clip(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.trim().to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… (truncated)", text[..end].trim_end())
}
