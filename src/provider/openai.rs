//! OpenAI Chat Completions provider.
//!
//! Works with the official API and any OpenAI-compatible server (Ollama, LM
//! Studio, vLLM, OpenRouter, DeepSeek, Moonshot, …). Streaming uses SSE; if the
//! server ignores `stream: true` and returns a plain JSON body, the response is
//! still handled correctly.

use std::io::BufRead;

use serde_json::{Value, json};

use super::sse::SseReader;
use super::{
    ChatRequest, Provider, StreamEvent, StreamOutcome, content_text, emit, http_agent,
    http_status_error, parse_retry_after, parse_tool_input, stream_io_error, transport_error,
};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, Message, Role, Usage};

/// OpenAI-compatible chat provider.
pub struct OpenAiProvider {
    provider_name: String,
    url: String,
    api_key: Option<String>,
    agent: ureq::Agent,
    /// Official OpenAI accepts `stream_options`; many compatible servers reject it.
    include_stream_usage: bool,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
}

impl OpenAiProvider {
    pub fn new(config: &Config) -> Result<Self> {
        let base = config.effective_base_url();
        Ok(OpenAiProvider {
            provider_name: config.provider.clone(),
            include_stream_usage: base.contains("api.openai.com"),
            url: format!("{base}/chat/completions"),
            api_key: config.api_key.clone(),
            agent: http_agent(config)?,
        })
    }

    fn request_body(&self, request: &ChatRequest<'_>) -> Value {
        let mut messages = Vec::new();
        if !request.system.is_empty() {
            messages.push(json!({"role": "system", "content": request.system}));
        }
        messages.extend(messages_payload(request.messages));

        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": true,
            "max_tokens": request.max_tokens,
            "temperature": request.temperature,
        });
        if !request.tools.is_empty() {
            body["tools"] = Value::Array(request.tools.iter().map(tool_payload).collect());
        }
        if self.include_stream_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        body
    }

    fn consume_stream<R: BufRead>(
        &self,
        reader: R,
        sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
        let mut sse = SseReader::new(reader);
        let mut text = String::new();
        let mut thinking = String::new();
        let mut calls: Vec<PartialCall> = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason = String::new();

        while let Some(message) = sse.next_message()? {
            let data = message.data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                break;
            }
            let value: Value = match serde_json::from_str(data) {
                Ok(value) => value,
                Err(_) => continue, // tolerate provider keep-alive junk
            };
            if let Some(error) = value.get("error") {
                let detail = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_string());
                return Err(Error::Provider(detail));
            }
            read_usage(&value, &mut usage);
            let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
                continue; // usage-only chunk
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                if !reason.is_empty() {
                    stop_reason = reason.to_string();
                }
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(chunk) = ["reasoning_content", "reasoning"]
                .into_iter()
                .find_map(|key| {
                    delta
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
            {
                thinking.push_str(chunk);
                emit(sink, StreamEvent::Thinking(chunk.to_string()))?;
            }
            if let Some(content) = delta.get("content") {
                let chunk = content_text(content);
                if !chunk.is_empty() {
                    text.push_str(&chunk);
                    emit(sink, StreamEvent::Text(chunk))?;
                }
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in tool_calls {
                    let index = call
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or(calls.len() as u64) as usize;
                    while calls.len() <= index {
                        calls.push(PartialCall::default());
                    }
                    let slot = &mut calls[index];
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            slot.id = id.to_string();
                        }
                    }
                    if let Some(function) = call.get("function") {
                        if let Some(name) = function.get("name").and_then(Value::as_str) {
                            if !name.is_empty() && name != slot.name {
                                let was_named = !slot.name.is_empty();
                                // Providers either repeat the full name or send it incrementally.
                                if !was_named || name.starts_with(slot.name.as_str()) {
                                    slot.name = name.to_string();
                                } else {
                                    slot.name.push_str(name);
                                }
                                if !was_named {
                                    let event = StreamEvent::ToolUseStart {
                                        index,
                                        id: slot.id.clone(),
                                        name: slot.name.clone(),
                                    };
                                    emit(sink, event)?;
                                }
                            }
                        }
                        if let Some(args) = function.get("arguments").and_then(Value::as_str) {
                            if !args.is_empty() {
                                slot.args.push_str(args);
                                emit(
                                    sink,
                                    StreamEvent::ToolUseArgs {
                                        index,
                                        delta: args.to_string(),
                                    },
                                )?;
                            }
                        }
                    }
                }
            }
        }

        let mut blocks = Vec::new();
        if !thinking.is_empty() {
            blocks.push(ContentBlock::Thinking { text: thinking });
        }
        if !text.is_empty() {
            blocks.push(ContentBlock::Text { text });
        }
        for (index, call) in calls.into_iter().enumerate() {
            if call.name.is_empty() {
                continue;
            }
            blocks.push(ContentBlock::ToolUse {
                id: if call.id.is_empty() {
                    format!("call_{index}")
                } else {
                    call.id
                },
                name: call.name,
                input: parse_tool_input(&call.args),
            });
        }

        finish_outcome(blocks, stop_reason, usage)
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
        read_usage(&value, &mut usage);
        let choice = value
            .get("choices")
            .and_then(|c| c.get(0))
            .ok_or_else(|| Error::Provider("response contained no choices".to_string()))?;
        let message = choice.get("message").cloned().unwrap_or(Value::Null);
        let mut blocks = Vec::new();
        if let Some(reasoning) = message
            .get("reasoning_content")
            .or_else(|| message.get("reasoning"))
            .and_then(Value::as_str)
        {
            if !reasoning.is_empty() {
                emit(sink, StreamEvent::Thinking(reasoning.to_string()))?;
                blocks.push(ContentBlock::Thinking {
                    text: reasoning.to_string(),
                });
            }
        }
        let text = content_text(&message["content"]);
        if !text.is_empty() {
            emit(sink, StreamEvent::Text(text.clone()))?;
            blocks.push(ContentBlock::Text { text });
        }
        for (index, call) in message
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let function = call.get("function").cloned().unwrap_or(Value::Null);
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let args = function
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default();
            blocks.push(ContentBlock::ToolUse {
                id: call
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{index}")),
                name,
                input: parse_tool_input(args),
            });
        }
        let stop_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        finish_outcome(blocks, stop_reason, usage)
    }
}

impl Provider for OpenAiProvider {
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
            .header("accept", "text/event-stream");
        if let Some(key) = &self.api_key {
            builder = builder.header("authorization", format!("Bearer {key}"));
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

fn finish_outcome(
    blocks: Vec<ContentBlock>,
    stop_reason: String,
    usage: Usage,
) -> Result<StreamOutcome> {
    if blocks.is_empty() {
        return Err(Error::Provider(
            "provider returned an empty message (no text, no tool calls)".to_string(),
        ));
    }
    let stop_reason = if stop_reason.is_empty() {
        if blocks.iter().any(ContentBlock::is_tool_use) {
            "tool_use".to_string()
        } else {
            "stop".to_string()
        }
    } else {
        stop_reason
    };
    Ok(StreamOutcome {
        blocks,
        stop_reason,
        usage,
    })
}

fn read_usage(value: &Value, usage: &mut Usage) {
    let Some(entry) = value.get("usage").filter(|u| !u.is_null()) else {
        return;
    };
    if let Some(input) = entry.get("prompt_tokens").and_then(Value::as_u64) {
        usage.input_tokens = input;
    }
    if let Some(output) = entry.get("completion_tokens").and_then(Value::as_u64) {
        usage.output_tokens = output;
    }
}

fn tool_payload(spec: &super::ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": spec.name,
            "description": spec.description,
            "parameters": spec.schema,
        }
    })
}

/// Convert neutral messages to OpenAI chat messages.
///
/// Tool results become dedicated `role: "tool"` messages, and they are emitted
/// before any sibling text so they always directly follow the assistant
/// `tool_calls` message that produced them.
pub(crate) fn messages_payload(messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        match message.role {
            Role::Assistant => {
                let text = message.text();
                let calls: Vec<Value> = message
                    .blocks
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { id, name, input } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": input.to_string()},
                        })),
                        _ => None,
                    })
                    .collect();
                if text.is_empty() && calls.is_empty() {
                    continue;
                }
                let mut entry = json!({
                    "role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { Value::String(text) },
                });
                if !calls.is_empty() {
                    entry["tool_calls"] = Value::Array(calls);
                }
                out.push(entry);
            }
            Role::User => {
                let mut text = String::new();
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text { text: chunk } => text.push_str(chunk),
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => out.push(json!({
                            "role": "tool",
                            "tool_call_id": tool_use_id,
                            "content": content,
                        })),
                        _ => {}
                    }
                }
                if !text.is_empty() {
                    out.push(json!({"role": "user", "content": text}));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_results_become_tool_messages() {
        let messages = vec![
            Message::user("read the file"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read".into(),
                input: json!({"path": "a.txt"}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "contents".into(),
                is_error: false,
            }]),
        ];
        let payload = messages_payload(&messages);
        assert_eq!(payload.len(), 3);
        assert_eq!(payload[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(payload[2]["role"], "tool");
        assert_eq!(payload[2]["tool_call_id"], "call_1");
    }

    #[test]
    fn assistant_with_only_thinking_is_dropped() {
        let messages = vec![Message::assistant(vec![ContentBlock::Thinking {
            text: "hmm".into(),
        }])];
        assert!(messages_payload(&messages).is_empty());
    }

    fn test_provider() -> OpenAiProvider {
        OpenAiProvider {
            provider_name: "openai".into(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
            include_stream_usage: false,
        }
    }

    #[test]
    fn full_response_is_parsed_with_tool_call() {
        let provider = test_provider();
        let body = json!({
            "choices": [{
                "message": {
                    "content": "checking",
                    "tool_calls": [{
                        "id": "call_9",
                        "function": {"name": "ls", "arguments": "{\"path\":\".\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        })
        .to_string();
        let mut echoed = String::new();
        let outcome = provider
            .consume_full(&body, &mut |event| {
                if let StreamEvent::Text(text) = event {
                    echoed.push_str(&text);
                }
                true
            })
            .unwrap();
        assert_eq!(echoed, "checking");
        assert_eq!(outcome.usage.input_tokens, 11);
        assert_eq!(outcome.blocks.len(), 2);
        assert!(outcome.blocks.iter().any(ContentBlock::is_tool_use));
    }

    #[test]
    fn consumer_can_abort_the_stream() {
        let provider = OpenAiProvider {
            provider_name: "openai".into(),
            url: String::new(),
            api_key: None,
            agent: crate::provider::offline_agent(),
            include_stream_usage: false,
        };
        let chunks = [
            json!({"choices": [{"delta": {"content": "one"}}]}),
            json!({"choices": [{"delta": {"content": "two"}}]}),
        ];
        let mut stream = String::new();
        for chunk in &chunks {
            stream.push_str(&format!("data: {chunk}\n\n"));
        }
        stream.push_str("data: [DONE]\n\n");

        let mut seen = 0;
        let error = provider
            .consume_stream(std::io::Cursor::new(stream.into_bytes()), &mut |_| {
                seen += 1;
                false // stop after the first event
            })
            .unwrap_err();
        assert!(matches!(error, Error::Cancelled), "{error}");
        assert_eq!(seen, 1);
    }

    #[test]
    fn empty_message_is_an_error() {
        let body = json!({"choices": [{"message": {"content": ""}}]}).to_string();
        let provider = test_provider();
        let err = provider.consume_full(&body, &mut |_| true).unwrap_err();
        assert!(err.to_string().contains("empty message"), "{err}");
    }

    #[test]
    fn stream_assembles_split_tool_arguments() {
        let provider = test_provider();
        let chunks = [
            json!({"choices": [{"delta": {"content": "ok"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "c1",
                "function": {"name": "bash", "arguments": "{\"comm"}
            }]}}]}),
            json!({
                "choices": [{
                    "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "and\":\"ls\"}"}}]},
                    "finish_reason": "tool_calls"
                }]
            }),
        ];
        let mut stream = String::new();
        for chunk in &chunks {
            stream.push_str(&format!("data: {chunk}\n\n"));
        }
        stream.push_str("data: [DONE]\n\n");

        let mut events = Vec::new();
        let outcome = provider
            .consume_stream(std::io::Cursor::new(stream.into_bytes()), &mut |event| {
                events.push(event);
                true
            })
            .unwrap();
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
        assert_eq!(tool.0, "c1");
        assert_eq!(tool.1, "bash");
        assert_eq!(tool.2["command"], "ls");
        assert_eq!(outcome.stop_reason, "tool_calls");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Text(t) if t == "ok"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolUseStart { .. }))
        );
    }

    #[test]
    fn stream_does_not_duplicate_dual_reasoning_fields() {
        let provider = test_provider();
        let stream = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"reasoning_content": "plan", "reasoning": "plan"}}]}),
            json!({"choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}]}),
        );
        let mut thinking_events = Vec::new();
        let outcome = provider
            .consume_stream(std::io::Cursor::new(stream.into_bytes()), &mut |event| {
                if let StreamEvent::Thinking(chunk) = event {
                    thinking_events.push(chunk);
                }
                true
            })
            .unwrap();
        assert_eq!(thinking_events, vec!["plan"]);
        assert_eq!(
            outcome.blocks,
            vec![
                ContentBlock::Thinking {
                    text: "plan".into()
                },
                ContentBlock::text("done"),
            ]
        );
    }

    #[test]
    fn stream_assembles_incremental_tool_name_chunks() {
        let provider = test_provider();
        let stream = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "re"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "ad", "arguments": "{\"path\":\"a.txt\"}"}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        );
        let outcome = provider
            .consume_stream(std::io::Cursor::new(stream.into_bytes()), &mut |_| true)
            .unwrap();
        assert_eq!(
            outcome.blocks,
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "a.txt"}),
            }]
        );
    }

    #[test]
    fn consume_full_emits_thinking_event() {
        let provider = test_provider();
        let body = json!({
            "choices": [{
                "message": {"reasoning_content": "hmm", "content": "ok"},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let mut thoughts = Vec::new();
        let outcome = provider
            .consume_full(&body, &mut |event| {
                if let StreamEvent::Thinking(t) = event {
                    thoughts.push(t);
                }
                true
            })
            .unwrap();
        assert_eq!(thoughts, vec!["hmm"]);
        assert_eq!(outcome.blocks.len(), 2);
    }

    #[test]
    fn mimo_provider_reports_mimo_name() {
        let mut config = Config {
            provider: "mimo".into(),
            proxy: Some(String::new()),
            ..Config::default()
        };
        config.validate().unwrap();
        let provider = OpenAiProvider::new(&config).unwrap();
        assert_eq!(provider.name(), "mimo");
    }
}
