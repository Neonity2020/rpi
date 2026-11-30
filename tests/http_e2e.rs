//! End-to-end wire tests: a real loopback HTTP server, a real provider, a real
//! tool call. These cover the parts unit tests cannot: request headers, request
//! bodies, SSE framing over a socket, and the tool-result round trip.
//!
//! No network access is required and the API key is a dummy value.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rpi::agent::AgentSettings;
use rpi::provider;
use rpi::tools::ToolContext;
use rpi::{Agent, Config, PlainUi, Provider, Style, ToolRegistry};
use serde_json::{Value, json};
use std::sync::Arc;

struct Server {
    base_url: String,
    handle: thread::JoinHandle<Vec<Recorded>>,
}

#[derive(Debug)]
struct Recorded {
    path: String,
    headers: String,
    body: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    OpenAi,
    Anthropic,
}

fn sse_openai(value: &Value) -> String {
    format!("data: {value}\n\n")
}

fn sse_anthropic(value: &Value) -> String {
    format!(
        "event: {}\ndata: {value}\n\n",
        value["type"].as_str().unwrap_or("message")
    )
}

/// Spawn a server that answers request 1 with a `read` tool call and request 2
/// with the final answer, then shuts down.
fn spawn_server(flavor: Flavor) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let handle = thread::spawn(move || {
        let mut recorded = Vec::new();
        for turn in 0..2 {
            let (stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("read timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .expect("write timeout");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("request line");
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let mut content_length = 0usize;
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
                headers.push_str(&line);
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).expect("request body");
            recorded.push(Recorded {
                path,
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            });

            let payload = if turn == 0 {
                match flavor {
                    Flavor::OpenAi => vec![
                        sse_openai(&json!({"choices": [{"delta": {"tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "function": {"name": "read", "arguments": "{\"path\": \"hello.txt\"}"}
                        }]}}]})),
                        sse_openai(
                            &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                        ),
                        "data: [DONE]\n\n".to_string(),
                    ],
                    Flavor::Anthropic => vec![
                        sse_anthropic(&json!({
                            "type": "message_start",
                            "message": {"usage": {"input_tokens": 12}}
                        })),
                        sse_anthropic(&json!({
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read"}
                        })),
                        sse_anthropic(&json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"hello.txt\"}"}
                        })),
                        sse_anthropic(&json!({"type": "content_block_stop", "index": 0})),
                        sse_anthropic(&json!({
                            "type": "message_delta",
                            "delta": {"stop_reason": "tool_use"},
                            "usage": {"output_tokens": 4}
                        })),
                    ],
                }
            } else {
                match flavor {
                    Flavor::OpenAi => vec![
                        sse_openai(
                            &json!({"choices": [{"delta": {"content": "the file says hello"}}]}),
                        ),
                        sse_openai(&json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})),
                        "data: [DONE]\n\n".to_string(),
                    ],
                    Flavor::Anthropic => vec![
                        sse_anthropic(&json!({
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "text", "text": ""}
                        })),
                        sse_anthropic(&json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "text_delta", "text": "the file says hello"}
                        })),
                        sse_anthropic(&json!({"type": "content_block_stop", "index": 0})),
                        sse_anthropic(&json!({
                            "type": "message_delta",
                            "delta": {"stop_reason": "end_turn"}
                        })),
                    ],
                }
            };

            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
            )
            .expect("status line");
            for chunk in payload {
                stream.write_all(chunk.as_bytes()).expect("sse chunk");
                stream.flush().expect("flush");
            }
        }
        recorded
    });
    Server {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        handle,
    }
}

struct Workspace {
    root: PathBuf,
}

impl Workspace {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("rpi-http-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp dir");
        std::fs::write(root.join("hello.txt"), "hello from disk\n").expect("fixture");
        Workspace { root }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn config(base_url: String, provider: &str) -> Config {
    Config {
        provider: provider.to_string(),
        model: "test-model".to_string(),
        base_url: Some(base_url),
        api_key: Some("test-key".to_string()),
        max_tokens: 256,
        temperature: 0.0,
        max_steps: 4,
        timeout_secs: 15,
        allow_shell: false,
        // Never let a machine-wide proxy hijack loopback traffic.
        proxy: Some(String::new()),
        ..Config::default()
    }
}

fn run_turn(flavor: Flavor, provider_id: &str) -> (Vec<Recorded>, String, usize) {
    let server = spawn_server(flavor);
    let workspace = Workspace::new(provider_id);
    let mut config = config(server.base_url.clone(), provider_id);
    config.validate().expect("valid config");

    let agent_provider = provider::build(&config).expect("build provider");
    let settings = AgentSettings {
        model: config.model.clone(),
        system: "test system prompt".to_string(),
        max_tokens: config.max_tokens,
        temperature: config.temperature,
        max_steps: config.max_steps,
        context_window: config.effective_context_window(),
        auto_compact: config.auto_compact,
        conventions: Vec::new(),
        approval: config.approval,
        max_retries: config.max_retries,
    };
    let ctx = ToolContext::new(&workspace.root, false);
    let agent_provider: Arc<dyn Provider> = agent_provider.into();
    let mut agent = Agent::new(agent_provider, ToolRegistry::builtin(false), settings, ctx);

    let started = Instant::now();
    let report = agent
        .run_turn(
            "read hello.txt and tell me what it says",
            &mut PlainUi::new(Style::plain()),
        )
        .expect("turn succeeds");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(report.tool_calls, 1);
    assert_eq!(report.steps, 2);

    let recorded = server.handle.join().expect("server thread");
    (recorded, report.text, agent.messages().len())
}

#[test]
fn openai_wire_format_drives_a_tool_call() {
    let (recorded, text, message_count) = run_turn(Flavor::OpenAi, "openai");
    assert_eq!(recorded.len(), 2, "one request per provider round-trip");
    assert!(text.contains("the file says hello"), "{text}");
    assert_eq!(message_count, 4);

    let first = &recorded[0];
    assert_eq!(first.path, "/v1/chat/completions");
    let headers = first.headers.to_ascii_lowercase();
    assert!(
        headers.contains("authorization: bearer test-key"),
        "{headers}"
    );

    let body: Value = serde_json::from_str(&first.body).expect("json body");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["role"], "user");
    assert!(
        body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    assert_eq!(body["stream"], true);

    // The second request must carry the tool result back to the model.
    let second: Value = serde_json::from_str(&recorded[1].body).expect("json body");
    let roles: Vec<&str> = second["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "tool"]);
    assert!(
        second["messages"][3]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("hello from disk")
    );
}

#[test]
fn anthropic_wire_format_drives_a_tool_call() {
    let (recorded, text, message_count) = run_turn(Flavor::Anthropic, "anthropic");
    assert_eq!(recorded.len(), 2);
    assert!(text.contains("the file says hello"), "{text}");
    assert_eq!(message_count, 4);

    let first = &recorded[0];
    assert_eq!(first.path, "/v1/messages");
    let headers = first.headers.to_ascii_lowercase();
    assert!(headers.contains("x-api-key: test-key"), "{headers}");
    assert!(
        headers.contains("anthropic-version: 2023-06-01"),
        "{headers}"
    );

    let body: Value = serde_json::from_str(&first.body).expect("json body");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["system"], "test system prompt");
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(body["tools"][0]["input_schema"].is_object());

    // Tool result travels as a `user` message containing a tool_result block.
    let second: Value = serde_json::from_str(&recorded[1].body).expect("json body");
    let messages = second["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert!(
        messages[2]["content"][0]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("hello from disk")
    );
}

#[test]
fn http_error_bodies_surface_to_the_user() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        stream.set_nonblocking(false).expect("blocking");
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line == "\r\n" || line == "\n" {
                break;
            }
            line.clear();
        }
        let body = r#"{"error":{"message":"invalid model name"}}"#;
        write!(
            stream,
            "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("response");
        stream.flush().expect("flush");
    });

    let config = config(format!("http://127.0.0.1:{port}/v1"), "openai");
    let provider: Arc<dyn Provider> = provider::build(&config).expect("provider").into();
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        AgentSettings {
            model: config.model.clone(),
            system: String::new(),
            max_tokens: 64,
            temperature: 0.0,
            max_steps: 2,
            context_window: config.effective_context_window(),
            auto_compact: false,
            conventions: Vec::new(),
            approval: config.approval,
            max_retries: 0,
        },
        ToolContext::new(std::env::temp_dir(), false),
    );
    let error = agent
        .run_turn("hi", &mut PlainUi::new(Style::plain()))
        .expect_err("404 must fail the turn")
        .to_string();
    assert!(error.contains("404"), "{error}");
    assert!(error.contains("invalid model name"), "{error}");
    assert!(error.contains("check base_url"), "{error}");
    handle.join().expect("server thread");
}

#[test]
fn transient_429_is_retried_and_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for attempt in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            panic!("timed out waiting for request {attempt}");
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            stream.set_nonblocking(false).expect("blocking");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_length = 0usize;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut req_body = vec![0u8; content_length];
            reader.read_exact(&mut req_body).expect("request body");

            if attempt == 0 {
                let err_body = r#"{"error":{"message":"rate limited"}}"#;
                write!(
                    stream,
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 0\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err_body}",
                    err_body.len()
                )
                .expect("429 response");
            } else {
                let sse_body = format!(
                    "{}{}{}",
                    sse_openai(&json!({
                        "choices": [{"delta": {"content": "recovered after retry"}, "finish_reason": null}]
                    })),
                    sse_openai(&json!({
                        "choices": [{"delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 4}
                    })),
                    "data: [DONE]\n\n"
                );
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse_body}",
                    sse_body.len()
                )
                .expect("200 response");
            }
            stream.flush().expect("flush");
        }
    });

    let config = config(format!("http://127.0.0.1:{port}/v1"), "openai");
    let provider: Arc<dyn Provider> = provider::build(&config).expect("provider").into();
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        AgentSettings {
            model: config.model.clone(),
            system: String::new(),
            max_tokens: 64,
            temperature: 0.0,
            max_steps: 2,
            context_window: config.effective_context_window(),
            auto_compact: false,
            conventions: Vec::new(),
            approval: config.approval,
            max_retries: config.max_retries,
        },
        ToolContext::new(std::env::temp_dir(), false),
    );
    let report = agent
        .run_turn("hi", &mut PlainUi::new(Style::plain()))
        .expect("429 should retry and succeed");
    assert_eq!(report.text, "recovered after retry");
    handle.join().expect("server thread");
}

#[test]
fn truncated_sse_stream_before_first_token_is_retried_and_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for attempt in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            panic!("timed out waiting for request {attempt}");
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            stream.set_nonblocking(false).expect("blocking");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_length = 0usize;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut req_body = vec![0u8; content_length];
            reader.read_exact(&mut req_body).expect("request body");

            if attempt == 0 {
                // Advertise a chunked SSE stream and drop immediately before the terminator.
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
                )
                .expect("partial sse header");
                stream.flush().expect("flush");
            } else {
                let sse_body = format!(
                    "{}{}{}",
                    sse_openai(&json!({
                        "choices": [{"delta": {"content": "recovered after stream drop"}, "finish_reason": null}]
                    })),
                    sse_openai(&json!({
                        "choices": [{"delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 4}
                    })),
                    "data: [DONE]\n\n"
                );
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse_body}",
                    sse_body.len()
                )
                .expect("200 response");
                stream.flush().expect("flush");
            }
        }
    });

    let config = config(format!("http://127.0.0.1:{port}/v1"), "openai");
    let provider: Arc<dyn Provider> = provider::build(&config).expect("provider").into();
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        AgentSettings {
            model: config.model.clone(),
            system: String::new(),
            max_tokens: 64,
            temperature: 0.0,
            max_steps: 2,
            context_window: config.effective_context_window(),
            auto_compact: false,
            conventions: Vec::new(),
            approval: config.approval,
            max_retries: config.max_retries,
        },
        ToolContext::new(std::env::temp_dir(), false),
    );
    let report = agent
        .run_turn("hi", &mut PlainUi::new(Style::plain()))
        .expect("pre-token stream EOF should retry and succeed");
    assert_eq!(report.text, "recovered after stream drop");
    handle.join().expect("server thread");
}
