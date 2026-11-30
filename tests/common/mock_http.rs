//! Loopback HTTP/SSE formatting helpers for wire-level integration tests.

#![allow(dead_code)]

use serde_json::Value;

/// Format a single OpenAI SSE `data:` frame.
pub fn sse_openai(value: &Value) -> String {
    format!("data: {value}\n\n")
}

/// Format a single Anthropic SSE `event:` + `data:` frame.
pub fn sse_anthropic(value: &Value) -> String {
    format!(
        "event: {}\ndata: {value}\n\n",
        value["type"].as_str().unwrap_or("message")
    )
}
