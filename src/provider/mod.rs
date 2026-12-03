//! Provider abstraction.
//!
//! A provider turns the neutral [`ChatRequest`] into one streaming HTTP call and
//! reports incremental [`StreamEvent`]s so the UI can render while tokens
//! arrive. The returned [`StreamOutcome`] is the authoritative assembled
//! assistant message: the agent loop only reads that, never the deltas.

pub mod anthropic;
pub mod openai;
pub mod sse;

use std::time::Duration;

use serde_json::Value;

use crate::config::{
    Config, PROVIDER_ANTHROPIC, PROVIDER_DEEPSEEK, PROVIDER_MIMO, PROVIDER_MINIMAX, PROVIDER_OPENAI,
};
use crate::error::{Error, Result};
use crate::model::{ContentBlock, Message, Usage};

/// Tool description handed to the model.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// One provider call.
pub struct ChatRequest<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub max_tokens: u32,
    pub temperature: f64,
}

/// Incremental output from a streaming call.
#[derive(Clone, Debug)]
pub enum StreamEvent {
    /// Visible answer text.
    Text(String),
    /// Reasoning/thinking text (never replayed to the model).
    Thinking(String),
    /// A tool call started.
    ToolUseStart {
        index: usize,
        id: String,
        name: String,
    },
    /// A chunk of the tool call's JSON arguments.
    ToolUseArgs { index: usize, delta: String },
}

/// Assembled result of one provider call.
#[derive(Clone, Debug)]
pub struct StreamOutcome {
    pub blocks: Vec<ContentBlock>,
    pub stop_reason: String,
    pub usage: Usage,
}

/// Anything that can produce assistant messages from a conversation.
///
/// Providers are `Send + Sync` because each call runs on a worker thread while
/// the interactive loop keeps watching for Ctrl+C.
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;

    /// Stream one assistant message.
    ///
    /// `sink` returns `false` when the caller wants to stop, which must abort
    /// the request and surface [`Error::Cancelled`].
    fn stream(
        &self,
        request: &ChatRequest<'_>,
        sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome>;
}

/// Deliver one event to the consumer, aborting if it asked us to stop.
pub(crate) fn emit(sink: &mut dyn FnMut(StreamEvent) -> bool, event: StreamEvent) -> Result<()> {
    if sink(event) {
        Ok(())
    } else {
        Err(Error::Cancelled)
    }
}

/// Construct the configured provider.
pub fn build(config: &Config) -> Result<Box<dyn Provider>> {
    match config.provider.as_str() {
        PROVIDER_OPENAI | PROVIDER_MIMO | PROVIDER_DEEPSEEK => {
            Ok(Box::new(openai::OpenAiProvider::new(config)?))
        }
        PROVIDER_ANTHROPIC | PROVIDER_MINIMAX => {
            Ok(Box::new(anthropic::AnthropicProvider::new(config)?))
        }
        other => Err(Error::Config(format!("unsupported provider '{other}'"))),
    }
}

/// Shared HTTP agent: bounded connect/read timeouts, no global deadline (a
/// long stream legitimately outlives any fixed total budget), and explicit
/// proxy control so `RPI_PROXY=` can bypass a corporate proxy for local models.
pub(crate) fn http_agent(config: &Config) -> Result<ureq::Agent> {
    let timeout = Duration::from_secs(config.timeout_secs.max(1));
    let mut builder = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(timeout))
        .timeout_per_read(Some(timeout))
        .timeout_global(None)
        // Status handling is ours, so error bodies can be reported verbatim.
        .http_status_as_error(false);
    if config.proxy_disabled() {
        builder = builder.proxy(None);
    } else if let Some(url) = config.proxy.as_deref() {
        let proxy = ureq::Proxy::new(url)
            .map_err(|e| Error::Config(format!("invalid proxy url '{url}': {e}")))?;
        builder = builder.proxy(Some(proxy));
    }
    Ok(ureq::Agent::new_with_config(builder.build()))
}

/// Agent for tests that must never touch the network or an env proxy.
#[cfg(test)]
pub(crate) fn offline_agent() -> ureq::Agent {
    let config = Config {
        proxy: Some(String::new()),
        timeout_secs: 1,
        ..Config::default()
    };
    http_agent(&config).expect("offline test agent")
}

/// Format an HTTP status error body into one actionable message.
fn format_http_error(status: u16, reason: &str, body: &str) -> String {
    let detail = crate::error::clip(body, 2000);
    let hint = match status {
        401 | 403 => " (check the API key / RPI_API_KEY)",
        404 => " (check base_url and model name)",
        429 => " (rate limited; retry later)",
        _ => "",
    };
    format!("{status} {reason}{hint}: {detail}")
}

/// Parse an integer `retry-after` header (seconds), clamped to `0..=30`s.
pub(crate) fn parse_retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.min(30)))
}

/// Classify a non-2xx HTTP status into a retryable [`Error::TransientHttp`] or
/// fatal [`Error::Http`].
pub(crate) fn http_status_error(
    status: u16,
    reason: &str,
    body: &str,
    retry_after: Option<Duration>,
) -> Error {
    let message = format_http_error(status, reason, body);
    if matches!(status, 429 | 500 | 502 | 503 | 529) {
        Error::TransientHttp {
            message,
            retry_after,
        }
    } else {
        Error::Http(message)
    }
}

/// True for transient socket/stream I/O failures worth retrying before output is emitted.
pub(crate) fn is_transient_io_kind(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

/// Classify a `ureq` transport failure into [`Error::TransientHttp`] or [`Error::Http`].
///
/// `ConnectionRefused` fails fast rather than retrying.
pub(crate) fn transport_error(url: &str, err: ureq::Error) -> Error {
    let message = format!("request to {url} failed: {err}");
    let transient = match &err {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(io) => is_transient_io_kind(io.kind()),
        _ => false,
    };
    if transient {
        Error::TransientHttp {
            message,
            retry_after: None,
        }
    } else {
        Error::Http(message)
    }
}

/// Upgrade transient stream-read [`Error::Io`] errors into [`Error::TransientHttp`].
pub(crate) fn stream_io_error(url: &str, err: Error) -> Error {
    match err {
        Error::Io(io) if is_transient_io_kind(io.kind()) => Error::TransientHttp {
            message: format!("stream from {url} interrupted: {io}"),
            retry_after: None,
        },
        other => other,
    }
}

/// Extract concatenated text from a provider content value that is either a
/// plain string or an array of `{type:"text",text:...}` parts.
pub(crate) fn content_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    if let Some(parts) = value.as_array() {
        let mut out = String::new();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        return out;
    }
    String::new()
}

/// Parse tool-call arguments, preserving unparseable payloads instead of
/// failing the whole turn.
pub(crate) fn parse_tool_input(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::Object(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(other) => serde_json::json!({ "value": other }),
        Err(_) => serde_json::json!({ "_raw": trimmed }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_agent_accepts_socks_http_and_disabled_proxies() {
        for proxy in [
            Some("socks5h://127.0.0.1:10808".to_string()),
            Some("http://127.0.0.1:10808".to_string()),
            Some(String::new()),
        ] {
            let config = Config {
                proxy,
                ..Config::default()
            };
            assert!(http_agent(&config).is_ok());
        }
    }

    #[test]
    fn http_status_error_classifies_transient_vs_fatal() {
        for status in [429, 500, 502, 503, 529] {
            let err = http_status_error(status, "Err", "busy", Some(Duration::from_secs(2)));
            assert!(
                matches!(err, Error::TransientHttp { .. }),
                "status {status} should be transient: {err}"
            );
        }
        for status in [400, 401, 403, 404] {
            let err = http_status_error(status, "Err", "bad", None);
            assert!(
                matches!(err, Error::Http(_)),
                "status {status} should be fatal: {err}"
            );
        }
    }

    #[test]
    fn transport_error_retries_resets_and_fails_fast_on_connection_refused() {
        let reset = transport_error(
            "https://example.com",
            ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset",
            )),
        );
        assert!(matches!(reset, Error::TransientHttp { .. }), "{reset}");

        let refused = transport_error(
            "https://example.com",
            ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "refused",
            )),
        );
        assert!(matches!(refused, Error::Http(_)), "{refused}");
    }

    #[test]
    fn parse_retry_after_clamps_seconds() {
        let mut headers = ureq::http::HeaderMap::new();
        headers.insert("retry-after", "120".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(30)));
    }

    #[test]
    fn stream_io_error_upgrades_transient_io_kinds() {
        let eof = stream_io_error(
            "https://example.com",
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "eof",
            )),
        );
        assert!(matches!(eof, Error::TransientHttp { .. }), "{eof}");

        let other = stream_io_error("https://example.com", Error::Provider("bad sse".into()));
        assert!(matches!(other, Error::Provider(_)), "{other}");
    }
}
