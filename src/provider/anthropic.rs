//! Anthropic Messages API provider (`/v1/messages`).
//!
//! Differences from the OpenAI shape that this module encodes:
//! - the system prompt is a top-level field, not a message;
//! - tool schemas live in `input_schema`;
//! - tool results travel inside a `user` message as `tool_result` blocks;
//! - streaming uses typed events (`content_block_start` / `content_block_delta`);
//! - thinking blocks cannot be replayed without their signature, so they are
//!   never echoed back to the API.

use std::io::BufRead;

use serde_json::{Value, json};

use super::sse::SseReader;
use super::{
    ChatRequest, Provider, StreamEvent, StreamOutcome, content_text, emit, http_agent,
    http_status_error, parse_retry_after, parse_tool_input, stream_io_error, transport_error,
};
use crate::config::{Config, PROVIDER_MINIMAX};
use crate::error::{Error, Result};
use crate::model::{ContentBlock, Message, Role, Usage};

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic Messages provider.
pub struct AnthropicProvider {
    provider_name: String,
    url: String,
    api_key: Option<String>,
    agent: ureq::Agent,
}

enum BlockAcc {
    Empty,
    Text(String),
    Thinking(String),
    ToolUse {
        id: String,
        name: String,
        json: String,
        seed_input: Option<Value>,
    },
}

impl AnthropicProvider {
    pub fn new(config: &Config) -> Result<Self> {
        let base = config.effective_base_url();
        Ok(AnthropicProvider {
            provider_name: config.provider.clone(),
            url: format!("{base}/messages"),
            api_key: config.api_key.clone(),
            agent: http_agent(config)?,
        })
    }

    fn request_body(&self, request: &ChatRequest<'_>) -> Value {
        let mut messages = messages_payload(request.messages);
        mark_last_user_cache_breakpoint(&mut messages);
        // Anthropic caps temperature at 1.0; MiniMax requires strictly positive (0.0, 1.0].
        let temperature = if self.provider_name == PROVIDER_MINIMAX {
            request.temperature.clamp(0.01, 1.0)
        } else {
            request.temperature.min(1.0)
        };
        let mut body = json!({
            "model": request.model,
            "max_tokens": request.max_tokens,
            "messages": messages,
            "stream": true,
            "temperature": temperature,
        });
        if !request.system.is_empty() {
            body["system"] = json!([{
                "type": "text",
                "text": request.system,
                "cache_control": {"type": "ephemeral"},
            }]);
        }
        if !request.tools.is_empty() {
            let mut tools: Vec<Value> = request
                .tools
                .iter()
                .map(|spec| {
                    json!({
                        "name": spec.name,
                        "description": spec.description,
                        "input_schema": spec.schema,
                    })
                })
                .collect();
            if let Some(last) = tools.last_mut() {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
            body["tools"] = Value::Array(tools);
        }
        body
    }

    fn consume_stream<R: BufRead>(
        &self,
        reader: R,
        sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
        let mut sse = SseReader::new(reader);
        let mut blocks: Vec<BlockAcc> = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason = String::new();

        while let Some(message) = sse.next_message()? {
            let data = message.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let value: Value = match serde_json::from_str(data) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let kind = value
                .get("type")
                .and_then(Value::as_str)
                .or(message.event.as_deref())
                .unwrap_or_default();

            match kind {
                "message_start" => {
                    if let Some(entry) = value.get("message").and_then(|m| m.get("usage")) {
                        read_usage(entry, &mut usage);
                    }
                    if let Some(reason) = value
                        .get("message")
                        .and_then(|m| m.get("stop_reason"))
                        .and_then(Value::as_str)
                        && !reason.is_empty()
                    {
                        stop_reason = reason.to_string();
                    }
                }
                "content_block_start" => {
                    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let block = value.get("content_block").cloned().unwrap_or(Value::Null);
                    while blocks.len() <= index {
                        blocks.push(BlockAcc::Empty);
                    }
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let seed_input = block
                                .get("input")
                                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                                .cloned();
                            emit(
                                sink,
                                StreamEvent::ToolUseStart {
                                    index,
                                    id: id.clone(),
                                    name: name.clone(),
                                },
                            )?;
                            blocks[index] = BlockAcc::ToolUse {
                                id,
                                name,
                                json: String::new(),
                                seed_input,
                            };
                        }
                        "thinking" => {
                            let seed = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !seed.is_empty() {
                                emit(sink, StreamEvent::Thinking(seed.to_string()))?;
                            }
                            match &mut blocks[index] {
                                BlockAcc::Thinking(existing) => existing.push_str(seed),
                                slot => *slot = BlockAcc::Thinking(seed.to_string()),
                            }
                        }
                        _ => {
                            let seed = block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !seed.is_empty() {
                                emit(sink, StreamEvent::Text(seed.to_string()))?;
                            }
                            match &mut blocks[index] {
                                BlockAcc::Text(existing) => existing.push_str(seed),
                                slot => *slot = BlockAcc::Text(seed.to_string()),
                            }
                        }
                    }
                }
                "content_block_delta" => {
                    let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let delta = value.get("delta").cloned().unwrap_or(Value::Null);
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            let chunk = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !chunk.is_empty() {
                                push_text(&mut blocks, index, chunk);
                                emit(sink, StreamEvent::Text(chunk.to_string()))?;
                            }
                        }
                        "thinking_delta" => {
                            let chunk = delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !chunk.is_empty() {
                                push_thinking(&mut blocks, index, chunk);
                                emit(sink, StreamEvent::Thinking(chunk.to_string()))?;
                            }
                        }
                        "input_json_delta" => {
                            let chunk = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !chunk.is_empty() {
                                if let Some(BlockAcc::ToolUse { json, .. }) = blocks.get_mut(index)
                                {
                                    json.push_str(chunk);
                                }
                                emit(
                                    sink,
                                    StreamEvent::ToolUseArgs {
                                        index,
                                        delta: chunk.to_string(),
                                    },
                                )?;
                            }
                        }
                        _ => {}
                    }
                }
                "message_delta" => {
                    if let Some(entry) = value.get("usage") {
                        read_usage(entry, &mut usage);
                    }
                    if let Some(reason) = value
                        .get("delta")
                        .and_then(|d| d.get("stop_reason"))
                        .and_then(Value::as_str)
                        && !reason.is_empty()
                    {
                        stop_reason = reason.to_string();
                    }
                }
                "error" => {
                    let detail = value
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string());
                    return Err(Error::Provider(detail));
                }
                "ping" | "content_block_stop" | "message_stop" => {}
                _ => {}
            }
        }

        let mut out = Vec::new();
        for (index, block) in blocks.into_iter().enumerate() {
            match block {
                BlockAcc::Text(text) if !text.is_empty() => out.push(ContentBlock::Text { text }),
                BlockAcc::Thinking(text) if !text.is_empty() => {
                    out.push(ContentBlock::Thinking { text });
                }
                BlockAcc::ToolUse {
                    id,
                    name,
                    json,
                    seed_input,
                } => {
                    if name.is_empty() {
                        continue;
                    }
                    let input = if json.trim().is_empty() {
                        seed_input.unwrap_or_else(|| json!({}))
                    } else {
                        parse_tool_input(&json)
                    };
                    out.push(ContentBlock::ToolUse {
                        id: if id.is_empty() {
                            format!("toolu_{index}")
                        } else {
                            id
                        },
                        name,
                        input,
                    });
                }
                _ => {}
            }
        }

        if out.is_empty() {
            return Err(Error::Provider(
                "provider returned an empty message (no text, no tool calls)".to_string(),
            ));
        }
        if stop_reason.is_empty() {
            stop_reason = if out.iter().any(ContentBlock::is_tool_use) {
                "tool_use".to_string()
            } else {
                "end_turn".to_string()
            };
        }
        Ok(StreamOutcome {
            blocks: out,
            stop_reason,
            usage,
        })
    }

    fn consume_full(
        &self,
        body: &str,
        sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
        let value: Value = serde_json::from_str(body)
            .map_err(|e| Error::Provider(format!("unexpected non-stream response: {e}")))?;
        if let Some(error) = value.get("error") {
            return Err(Error::Provider(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_string()),
            ));
        }
        let mut usage = Usage::default();
        if let Some(entry) = value.get("usage") {
            read_usage(entry, &mut usage);
        }
        let mut blocks = Vec::new();
        for block in value
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    let text = content_text(block.get("text").unwrap_or(&Value::Null));
                    if !text.is_empty() {
                        emit(sink, StreamEvent::Text(text.clone()))?;
                        blocks.push(ContentBlock::Text { text });
                    }
                }
                "thinking" => {
                    if let Some(text) = block.get("thinking").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        emit(sink, StreamEvent::Thinking(text.to_string()))?;
                        blocks.push(ContentBlock::Thinking {
                            text: text.to_string(),
                        });
                    }
                }
                "tool_use" => {
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if name.is_empty() {
                        continue;
                    }
                    blocks.push(ContentBlock::ToolUse {
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name,
                        input: block.get("input").cloned().unwrap_or_else(|| json!({})),
                    });
                }
                _ => {}
            }
        }
        if blocks.is_empty() {
            return Err(Error::Provider(
                "provider returned an empty message (no text, no tool calls)".to_string(),
            ));
        }
        let stop_reason = value
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        Ok(StreamOutcome {
            blocks,
            stop_reason,
            usage,
        })
    }
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.provider_name
    }

    fn stream(
        &self,
        request: &ChatRequest<'_>,
        sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
        let body = self.request_body(request);
        let mut builder = self
            .agent
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .header("anthropic-version", ANTHROPIC_VERSION);
        if let Some(key) = &self.api_key {
            builder = builder.header("x-api-key", key.clone());
        }
        let mut response = builder
            .send_json(&body)
            .map_err(|e| transport_error(&self.url, e))?;

        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let detail = response
                .body_mut()
                .read_to_string()
                .unwrap_or_else(|e| format!("<unreadable error body: {e}>"));
            return Err(http_status_error(
                status.as_u16(),
                status.canonical_reason().unwrap_or(""),
                &detail,
                retry_after,
            ));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("text/event-stream") {
            let reader = std::io::BufReader::new(response.body_mut().as_reader());
            self.consume_stream(reader, sink)
                .map_err(|e| stream_io_error(&self.url, e))
        } else {
            let body = response
                .body_mut()
                .read_to_string()
                .map_err(|e| transport_error(&self.url, e))?;
            self.consume_full(&body, sink)
        }
    }
}

fn push_text(blocks: &mut Vec<BlockAcc>, index: usize, chunk: &str) {
    while blocks.len() <= index {
        blocks.push(BlockAcc::Text(String::new()));
    }
    match &mut blocks[index] {
        BlockAcc::Text(text) => text.push_str(chunk),
        other => *other = BlockAcc::Text(chunk.to_string()),
    }
}

fn push_thinking(blocks: &mut Vec<BlockAcc>, index: usize, chunk: &str) {
    while blocks.len() <= index {
        blocks.push(BlockAcc::Thinking(String::new()));
    }
    match &mut blocks[index] {
        BlockAcc::Thinking(text) => text.push_str(chunk),
        other => *other = BlockAcc::Thinking(chunk.to_string()),
    }
}

fn mark_last_user_cache_breakpoint(messages: &mut [Value]) {
    if messages.len() < 2 {
        return;
    }
    if let Some(user_msg) = messages.iter_mut().rev().find(|m| m["role"] == "user")
        && let Some(last_block) = user_msg
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .and_then(|blocks| blocks.last_mut())
    {
        last_block["cache_control"] = json!({"type": "ephemeral"});
    }
}

fn read_usage(entry: &Value, usage: &mut Usage) {
    if let Some(input) = entry.get("input_tokens").and_then(Value::as_u64) {
        usage.input_tokens = input;
    }
    if let Some(output) = entry.get("output_tokens").and_then(Value::as_u64) {
        usage.output_tokens = output;
    }
    if let Some(cache_read) = entry.get("cache_read_input_tokens").and_then(Value::as_u64) {
        usage.cache_read_tokens = cache_read;
    }
    if let Some(cache_creation) = entry
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
    {
        usage.cache_creation_tokens = cache_creation;
    }
}

/// Convert neutral messages to Anthropic `messages`.
///
/// Consecutive same-role messages are merged (the API requires alternation) and
/// tool results are folded into the preceding user turn.
pub(crate) fn messages_payload(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let mut content: Vec<Value> = Vec::new();
        for block in &message.blocks {
            match block {
                ContentBlock::Text { text } => {
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                }
                // Thinking blocks require a signature to be replayed; drop them.
                ContentBlock::Thinking { .. } => {}
                ContentBlock::ToolUse { id, name, input } => content.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": input,
                })),
                ContentBlock::ToolResult {
                    tool_use_id,
                    content: result,
                    is_error,
                } => content.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": [{"type": "text", "text": result}],
                    "is_error": is_error,
                })),
            }
        }
        if content.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(array) = last["content"].as_array_mut() {
                    array.extend(content);
                }
            }
            _ => out.push(json!({"role": role, "content": content})),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_results_are_folded_into_user_content() {
        let messages = vec![
            Message::user("go"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "tu_1".into(),
                name: "ls".into(),
                input: json!({}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "tu_1".into(),
                content: "src/".into(),
                is_error: false,
            }]),
        ];
        let payload = messages_payload(&messages);
        assert_eq!(payload.len(), 3);
        assert_eq!(payload[2]["role"], "user");
        assert_eq!(payload[2]["content"][0]["type"], "tool_result");
        assert_eq!(payload[2]["content"][0]["tool_use_id"], "tu_1");
    }

    #[test]
    fn consecutive_user_messages_are_merged() {
        let messages = vec![Message::user("one"), Message::user("two")];
        let payload = messages_payload(&messages);
        assert_eq!(payload.len(), 1);
        assert_eq!(payload[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn thinking_blocks_are_not_replayed() {
        let messages = vec![Message::assistant(vec![
            ContentBlock::Thinking {
                text: "secret".into(),
            },
            ContentBlock::text("answer"),
        ])];
        let payload = messages_payload(&messages);
        assert_eq!(payload[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(payload[0]["content"][0]["text"], "answer");
    }

    #[test]
    fn stream_assembles_text_and_tool_use() {
        let provider = AnthropicProvider {
            provider_name: "anthropic".to_string(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
        };
        let stream = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Looking\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_9\",\"name\":\"bash\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls -a\\\"}\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let outcome = provider
            .consume_stream(
                std::io::Cursor::new(stream.as_bytes().to_vec()),
                &mut |_| true,
            )
            .unwrap();
        assert_eq!(outcome.stop_reason, "tool_use");
        assert_eq!(outcome.usage.input_tokens, 12);
        assert_eq!(outcome.usage.output_tokens, 5);
        let tool = outcome
            .blocks
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => Some((id.clone(), name.clone(), input.clone())),
                _ => None,
            })
            .expect("tool use");
        assert_eq!(tool.0, "tu_9");
        assert_eq!(tool.1, "bash");
        assert_eq!(tool.2["command"], "ls -a");
    }

    #[test]
    fn provider_error_events_are_surfaced() {
        let provider = AnthropicProvider {
            provider_name: "anthropic".to_string(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
        };
        let stream = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let err = provider
            .consume_stream(
                std::io::Cursor::new(stream.as_bytes().to_vec()),
                &mut |_| true,
            )
            .unwrap_err();
        assert!(err.to_string().contains("Overloaded"), "{err}");
    }

    #[test]
    fn duplicate_content_block_start_preserves_accumulated_text() {
        let provider = AnthropicProvider {
            provider_name: "anthropic".to_string(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
        };
        let stream = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello \"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let outcome = provider
            .consume_stream(
                std::io::Cursor::new(stream.as_bytes().to_vec()),
                &mut |_| true,
            )
            .unwrap();
        assert_eq!(outcome.blocks, vec![ContentBlock::text("hello world")]);
    }

    #[test]
    fn stream_uses_inline_tool_input_when_no_json_deltas() {
        let provider = AnthropicProvider {
            provider_name: "anthropic".to_string(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
        };
        let stream = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read\",\"input\":{\"path\":\"a.txt\"}}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let outcome = provider
            .consume_stream(
                std::io::Cursor::new(stream.as_bytes().to_vec()),
                &mut |_| true,
            )
            .unwrap();
        assert_eq!(
            outcome.blocks,
            vec![ContentBlock::ToolUse {
                id: "tu_1".into(),
                name: "read".into(),
                input: json!({"path": "a.txt"}),
            }]
        );
    }

    #[test]
    fn consume_full_parses_text_thinking_and_tool_use() {
        let provider = AnthropicProvider {
            provider_name: "anthropic".to_string(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
        };
        let body = json!({
            "content": [
                {"type": "thinking", "thinking": "step 1"},
                {"type": "text", "text": "reading"},
                {"type": "tool_use", "id": "tu_2", "name": "ls", "input": {"path": "."}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 6}
        })
        .to_string();
        let mut events = Vec::new();
        let outcome = provider
            .consume_full(&body, &mut |e| {
                events.push(e);
                true
            })
            .unwrap();
        assert_eq!(outcome.stop_reason, "tool_use");
        assert_eq!(outcome.usage.input_tokens, 10);
        assert_eq!(outcome.usage.output_tokens, 6);
        assert_eq!(outcome.blocks.len(), 3);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Thinking(t) if t == "step 1"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Text(t) if t == "reading"))
        );
    }

    #[test]
    fn minimax_provider_reports_minimax_name_and_clamps_zero_temperature() {
        let mut config = Config {
            provider: "minimax".into(),
            proxy: Some(String::new()),
            ..Config::default()
        };
        config.validate().unwrap();
        let provider = AnthropicProvider::new(&config).unwrap();
        assert_eq!(provider.name(), "minimax");
        assert_eq!(
            provider.url,
            "https://api.minimaxi.com/anthropic/v1/messages"
        );

        let messages = [Message::user("hi")];
        let body = provider.request_body(&ChatRequest {
            model: &config.model,
            system: "sys",
            messages: &messages,
            tools: &[],
            max_tokens: 1024,
            temperature: 0.0,
        });
        assert_eq!(body["temperature"], json!(0.01));
    }
}
