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

use crate::config::{Config, PROVIDER_ANTHROPIC, PROVIDER_MIMO, PROVIDER_OPENAI};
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
        PROVIDER_OPENAI | PROVIDER_MIMO => Ok(Box::new(openai::OpenAiProvider::new(config)?)),
        PROVIDER_ANTHROPIC => Ok(Box::new(anthropic::AnthropicProvider::new(config)?)),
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

/// Read an error response body and turn it into one actionable message.
pub(crate) fn http_error(status: u16, reason: &str, body: &str) -> Error {
    let detail = crate::error::clip(body, 2000);
    let hint = match status {
        401 | 403 => " (check the API key / RPI_API_KEY)",
        404 => " (check base_url and model name)",
        429 => " (rate limited; retry later)",
        _ => "",
    };
    Error::Http(format!("{status} {reason}{hint}: {detail}"))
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
}
