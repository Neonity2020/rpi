//! JSONL RPC integration tests for the machine-facing stdio interface.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::workspace::TempWorkspace;
use serde_json::{Value, json};

struct RpcProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pending: Vec<Value>,
}

impl RpcProcess {
    fn start(home: &TempWorkspace, cwd: &TempWorkspace, base_url: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rpi"));
        // Scrub ambient RPI_* exports from the invoking shell so the assertions
        // below hold regardless of the developer's environment (RPI_PROVIDER,
        // RPI_SYSTEM_PROMPT, ...). Explicit values are applied afterwards.
        for (key, _) in std::env::vars() {
            if key.starts_with("RPI_") {
                command.env_remove(key);
            }
        }
        let mut child = command
            .args(["--mode", "rpc"])
            .current_dir(cwd.path())
            .env("HOME", home.path())
            .env("RPI_BASE_URL", base_url)
            .env("RPI_MODEL", "test-model")
            .env("RPI_API_KEY", "test-key")
            .env("RPI_PROXY", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start rpi rpc process");
        let stdin = child.stdin.take().expect("rpc stdin");
        let stdout = BufReader::new(child.stdout.take().expect("rpc stdout"));
        Self {
            child,
            stdin,
            stdout,
            pending: Vec::new(),
        }
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").expect("write rpc request");
        self.stdin.flush().expect("flush rpc request");
    }

    fn read(&mut self) -> Value {
        if !self.pending.is_empty() {
            return self.pending.remove(0);
        }
        self.read_wire()
    }

    fn read_wire(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read rpc output");
        assert!(!line.is_empty(), "rpc process closed stdout");
        serde_json::from_str(&line).expect("rpc output is JSON")
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let response = self.read_wire();
            if response["id"] == id {
                return response;
            }
            self.pending.push(response);
        }
    }

    fn finish_turn(&mut self) -> Value {
        loop {
            let event = self.read();
            if event["params"]["type"] == "turn.completed" {
                return event["params"]["payload"].clone();
            }
        }
    }

    fn stop(mut self) {
        let _ = self.stdin.flush();
        drop(self.stdin);
        let status = self.child.wait().expect("wait for rpi rpc process");
        assert!(status.success(), "rpi rpc exited with {status}");
    }
}

fn mock_openai_server(responses: Vec<String>) -> (String, thread::JoinHandle<()>) {
    let (base_url, _requests, handle) = mock_openai_server_with_capture(responses);
    (base_url, handle)
}

fn mock_openai_server_with_capture(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
    let address = listener.local_addr().expect("mock address");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_ref = Arc::clone(&captured);
    let handle = thread::spawn(move || {
        for body in responses {
            let (mut stream, _) = listener.accept().expect("accept provider request");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set provider read timeout");
            let mut reader = BufReader::new(stream.try_clone().expect("clone provider stream"));
            let mut line = String::new();
            let mut content_length = 0usize;
            while reader.read_line(&mut line).expect("read provider header") > 0 {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().expect("content length");
                }
                line.clear();
            }
            let mut request_body = vec![0; content_length];
            reader
                .read_exact(&mut request_body)
                .expect("read provider request body");
            if let Ok(parsed) = serde_json::from_slice::<Value>(&request_body) {
                captured_ref
                    .lock()
                    .expect("lock captured requests")
                    .push(parsed);
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("write provider response");
            stream.flush().expect("flush provider response");
        }
    });
    (format!("http://{address}/v1"), captured, handle)
}

fn text_response(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"delta": {"content": text}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
    )
}

#[test]
fn rpc_session_can_be_listed_and_resumed_from_jsonl_storage() {
    let home = TempWorkspace::new("rpc-home");
    let cwd = TempWorkspace::new("rpc-cwd");
    let (base_url, provider) = mock_openai_server(Vec::new());
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);

    let initialized = rpc.request(1, "initialize", json!({}));
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    assert_eq!(initialized["result"]["serverInfo"]["name"], "rpi");
    assert_eq!(initialized["result"]["capabilities"]["modelSwitch"], true);
    assert_eq!(initialized["result"]["provider"], "openai");
    assert_eq!(initialized["result"]["model"], "test-model");
    assert_eq!(initialized["result"]["baseUrl"], base_url);
    assert_eq!(initialized["result"]["hasApiKey"], true);

    let started = rpc.request(2, "session/start", json!({}));
    assert!(started["result"]["sessionId"].as_str().is_some());
    let session_id = started["result"]["sessionId"].as_str().unwrap().to_string();
    assert_eq!(started["result"]["resumeCursor"]["sessionId"], session_id);
    rpc.request(3, "session/stop", json!({"sessionId": session_id}));
    rpc.stop();

    let mut resumed = RpcProcess::start(&home, &cwd, &base_url);
    let sessions = resumed.request(4, "session/list", json!({}));
    assert_eq!(sessions["result"]["sessions"][0]["id"], session_id);
    let continued = resumed.request(5, "session/start", json!({"resumeSessionId": session_id}));
    assert_eq!(continued["result"]["sessionId"], session_id);
    resumed.request(6, "session/stop", json!({"sessionId": session_id}));
    resumed.stop();
    provider.join().expect("mock provider thread");
}

#[test]
fn rpc_streams_turn_events_and_waits_for_tool_approval() {
    let home = TempWorkspace::new("rpc-approval-home");
    let cwd = TempWorkspace::new("rpc-approval-cwd");
    let tool_arguments = json!({"path": "result.txt", "content": "approved"}).to_string();
    let tool_call = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call-1", "function": {"name": "write", "arguments": tool_arguments}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    );
    let (base_url, provider) = mock_openai_server(vec![tool_call, text_response("done")]);
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);

    rpc.request(1, "initialize", json!({}));
    let started = rpc.request(2, "session/start", json!({}));
    assert_eq!(started["result"]["approvalMode"], "ask");
    let session_id = started["result"]["sessionId"].as_str().unwrap();
    let turn = rpc.request(
        3,
        "turn/start",
        json!({"sessionId": session_id, "turnId": "turn-1", "input": "write a file"}),
    );
    assert_eq!(turn["result"]["turnId"], "turn-1");

    let mut saw_text = false;
    let mut started_call_id = None;
    let mut approval_call_id = None;
    let mut completed_call_id = None;
    loop {
        let event = rpc.read();
        assert_eq!(event["method"], "event");
        let params = &event["params"];
        match params["type"].as_str().unwrap_or_default() {
            "tool.started" => {
                started_call_id = params["payload"]["callId"].as_str().map(str::to_string);
            }
            "tool.approvalRequested" => {
                approval_call_id = params["payload"]["callId"].as_str().map(str::to_string);
                let request_id = params["payload"]["requestId"].clone();
                let response = rpc.request(
                    4,
                    "approval/respond",
                    json!({"sessionId": session_id, "requestId": request_id, "decision": "accept"}),
                );
                assert!(response.get("error").is_none(), "{response}");
            }
            "tool.completed" => {
                completed_call_id = params["payload"]["callId"].as_str().map(str::to_string);
            }
            "text.delta" => saw_text |= params["payload"]["delta"] == "done",
            "turn.completed" => {
                assert_eq!(params["payload"]["state"], "completed");
                assert!(params["payload"]["contextWindow"].as_u64().is_some());
                break;
            }
            _ => {}
        }
    }
    assert!(saw_text, "expected streamed assistant text");
    assert!(started_call_id.is_some(), "expected callId on tool.started");
    assert_eq!(approval_call_id, started_call_id);
    assert_eq!(completed_call_id, started_call_id);
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("result.txt")).unwrap(),
        "approved"
    );
    rpc.request(5, "session/stop", json!({"sessionId": session_id}));
    rpc.stop();
    provider.join().expect("mock provider thread");
}

#[test]
fn rpc_interrupts_pending_tool_approval_without_deadlock() {
    let home = TempWorkspace::new("rpc-interrupt-home");
    let cwd = TempWorkspace::new("rpc-interrupt-cwd");
    let tool_arguments = json!({"path": "blocked.txt", "content": "never"}).to_string();
    let tool_call = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call-1", "function": {"name": "write", "arguments": tool_arguments}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    );
    let (base_url, provider) = mock_openai_server(vec![tool_call]);
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);

    rpc.request(1, "initialize", json!({}));
    let started = rpc.request(2, "session/start", json!({"approvalMode": "ask"}));
    let session_id = started["result"]["sessionId"].as_str().unwrap();
    rpc.request(
        3,
        "turn/start",
        json!({"sessionId": session_id, "turnId": "turn-int", "input": "write blocked", "model": "gpt-4.1"}),
    );

    let completed_state;
    loop {
        let event = rpc.read();
        let params = &event["params"];
        match params["type"].as_str().unwrap_or_default() {
            "tool.approvalRequested" => {
                let history = rpc.request(4, "session/history", json!({"sessionId": session_id}));
                assert_eq!(history["error"]["code"], -32005);
                let interrupted = rpc.request(
                    5,
                    "turn/interrupt",
                    json!({"sessionId": session_id, "turnId": "turn-int"}),
                );
                assert!(interrupted.get("error").is_none(), "{interrupted}");
            }
            "turn.completed" => {
                completed_state = params["payload"]["state"].as_str().map(str::to_string);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(completed_state.as_deref(), Some("interrupted"));
    assert!(!cwd.path().join("blocked.txt").exists());
    let updated = rpc.request(6, "session/update", json!({"sessionId": session_id}));
    assert_eq!(updated["result"]["model"], "test-model");
    assert_eq!(updated["result"]["contextWindow"], 128_000);
    rpc.request(7, "session/stop", json!({"sessionId": session_id}));
    rpc.stop();
    provider.join().expect("mock provider thread");
}

#[test]
fn rpc_applies_system_instructions_model_override_and_survives_invalid_session_start() {
    let home = TempWorkspace::new("rpc-override-home");
    let cwd = TempWorkspace::new("rpc-override-cwd");
    let (base_url, captured, provider) = mock_openai_server_with_capture(vec![
        text_response("ok"),
        text_response(""),
        text_response("ok again"),
    ]);
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);

    let invalid = rpc.request(1, "session/start", json!({"approvalMode": "bogus"}));
    assert!(invalid.get("error").is_some(), "expected JSON-RPC error");

    let init = rpc.request(2, "initialize", json!({}));
    assert_eq!(init["result"]["protocolVersion"], 1);

    let started = rpc.request(
        3,
        "session/start",
        json!({"systemInstructions": "Running inside T3 Code test harness."}),
    );
    let session_id = started["result"]["sessionId"].as_str().unwrap();
    rpc.request(
        4,
        "turn/start",
        json!({
            "sessionId": session_id,
            "turnId": "turn-override",
            "input": "hello",
            "model": "gpt-4.1-mini"
        }),
    );

    let overridden = rpc.finish_turn();
    assert_eq!(overridden["state"], "completed");
    assert_eq!(overridden["contextWindow"], 1_000_000);
    let updated = rpc.request(5, "session/update", json!({"sessionId": session_id}));
    assert_eq!(updated["result"]["model"], "test-model");
    assert_eq!(updated["result"]["contextWindow"], 128_000);
    rpc.request(
        6,
        "turn/start",
        json!({"sessionId": session_id, "input": "failed override", "model": "gpt-5"}),
    );
    assert_eq!(rpc.finish_turn()["state"], "failed");
    rpc.request(
        7,
        "turn/start",
        json!({"sessionId": session_id, "input": "follow-up"}),
    );
    let normal = rpc.finish_turn();
    assert_eq!(normal["state"], "completed");
    assert_eq!(normal["contextWindow"], 128_000);

    let requests = captured.lock().expect("lock captured requests");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["model"], "gpt-4.1-mini");
    assert_eq!(requests[1]["model"], "gpt-5");
    assert_eq!(requests[2]["model"], "test-model");
    let system_message = requests[0]["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        system_message.contains("Running inside T3 Code test harness."),
        "expected systemInstructions in system prompt: {system_message}"
    );

    rpc.request(8, "session/stop", json!({"sessionId": session_id}));
    rpc.stop();
    provider.join().expect("mock provider thread");
}

#[test]
fn rpc_provider_switch_preserves_session_approval() {
    let home = TempWorkspace::new("rpc-provider-switch-home");
    let cwd = TempWorkspace::new("rpc-provider-switch-cwd");
    let (base_url, provider) = mock_openai_server(Vec::new());
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);
    let started = rpc.request(1, "session/start", json!({"approvalMode": "read-only"}));
    let session_id = &started["result"]["sessionId"];

    for (id, provider_name) in [(2, "deepseek"), (3, "openai")] {
        let updated = rpc.request(
            id,
            "session/update",
            json!({"sessionId": session_id, "provider": provider_name}),
        );
        assert_eq!(updated["result"]["provider"], provider_name);
        assert_eq!(updated["result"]["approvalMode"], "read-only");
    }
    rpc.stop();
    provider.join().unwrap();
}

#[test]
fn rpc_next_turn_recovers_history_after_a_save_failure() {
    use std::fs;
    use std::path::PathBuf;

    let home = TempWorkspace::new("rpc-save-retry-home");
    let cwd = TempWorkspace::new("rpc-save-retry-cwd");
    let (base_url, provider) =
        mock_openai_server(vec![text_response("first"), text_response("second")]);
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);
    let started = rpc.request(1, "session/start", json!({}));
    let session_id = &started["result"]["sessionId"];
    let listed = rpc.request(2, "session/list", json!({}));
    let path = PathBuf::from(listed["result"]["sessions"][0]["path"].as_str().unwrap());
    let backup = path.with_extension("backup");
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();

    rpc.request(
        3,
        "turn/start",
        json!({"sessionId": session_id, "input": "first prompt"}),
    );
    assert_eq!(rpc.finish_turn()["state"], "completed");
    fs::remove_dir(&path).unwrap();
    fs::rename(backup, &path).unwrap();

    rpc.request(
        4,
        "turn/start",
        json!({"sessionId": session_id, "input": "second prompt"}),
    );
    assert_eq!(rpc.finish_turn()["state"], "completed");
    let live = rpc.request(5, "session/history", json!({"sessionId": session_id}));
    rpc.request(6, "session/stop", json!({"sessionId": session_id}));
    let saved = rpc.request(7, "session/history", json!({"sessionId": session_id}));
    assert_eq!(saved["result"]["messageCount"], 4);
    assert_eq!(saved["result"]["messages"], live["result"]["messages"]);
    rpc.stop();
    provider.join().unwrap();
}

#[test]
fn rpc_supports_history_update_undo_and_compact() {
    let home = TempWorkspace::new("rpc-extra-home");
    let cwd = TempWorkspace::new("rpc-extra-cwd");
    let tool_arguments = json!({"path": "undo_me.txt", "content": "written by rpc"}).to_string();
    let tool_call = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call-undo", "function": {"name": "write", "arguments": tool_arguments}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    );
    let (base_url, captured, provider) = mock_openai_server_with_capture(vec![
        tool_call,
        text_response("file written"),
        text_response("second reply"),
    ]);
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);

    let init = rpc.request(1, "initialize", json!({}));
    assert_eq!(init["result"]["capabilities"]["sessionHistory"], true);
    assert_eq!(init["result"]["capabilities"]["sessionUpdate"], true);
    assert_eq!(init["result"]["capabilities"]["compaction"], true);
    assert_eq!(init["result"]["capabilities"]["undo"], true);

    let started = rpc.request(2, "session/start", json!({"approvalMode": "auto"}));
    let session_id = started["result"]["sessionId"].as_str().unwrap().to_string();
    assert_eq!(started["result"]["approvalMode"], "auto");
    assert_eq!(started["result"]["messageCount"], 0);

    // Turn 1: write a file via tool call
    rpc.request(
        3,
        "turn/start",
        json!({"sessionId": session_id, "turnId": "t1", "input": "create undo_me.txt"}),
    );
    loop {
        let event = rpc.read();
        if event["params"]["type"] == "turn.completed" {
            assert_eq!(event["params"]["payload"]["state"], "completed");
            break;
        }
    }
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("undo_me.txt")).unwrap(),
        "written by rpc"
    );

    // session/history returns active transcript and context metrics
    let history = rpc.request(4, "session/history", json!({"sessionId": session_id}));
    assert!(history["result"]["messageCount"].as_u64().unwrap() >= 3);
    assert!(
        history["result"]["context"]["contextWindow"]
            .as_u64()
            .is_some()
    );

    // session/undo removes the newly created file
    let undo = rpc.request(5, "session/undo", json!({"sessionId": session_id}));
    assert!(undo.get("error").is_none(), "{undo}");
    assert_eq!(undo["result"]["remaining"], 0);
    assert!(!cwd.path().join("undo_me.txt").exists());

    // session/update switches model and approval mode
    let updated = rpc.request(
        6,
        "session/update",
        json!({
            "sessionId": session_id,
            "model": "gpt-4.1",
            "approvalMode": "read-only"
        }),
    );
    assert!(updated.get("error").is_none(), "{updated}");
    assert_eq!(updated["result"]["model"], "gpt-4.1");
    assert_eq!(updated["result"]["approvalMode"], "read-only");

    // Turn 2 verifies updated model is sent to the provider
    rpc.request(
        7,
        "turn/start",
        json!({"sessionId": session_id, "turnId": "t2", "input": "summarize"}),
    );
    loop {
        let event = rpc.read();
        if event["params"]["type"] == "turn.completed" {
            assert_eq!(event["params"]["payload"]["state"], "completed");
            break;
        }
    }

    // session/compact succeeds cleanly (may return compacted: false on short transcript)
    let compact = rpc.request(8, "session/compact", json!({"sessionId": session_id}));
    assert!(compact.get("error").is_none(), "{compact}");
    assert!(compact["result"]["compacted"].is_boolean());

    let requests = captured.lock().expect("lock captured requests");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2]["model"], "gpt-4.1");

    rpc.request(9, "session/stop", json!({"sessionId": session_id}));
    // session/history still works for stopped sessions loaded from disk
    let persisted = rpc.request(10, "session/history", json!({"sessionId": session_id}));
    assert!(persisted.get("error").is_none(), "{persisted}");
    if compact["result"]["compacted"] == true {
        assert_eq!(
            persisted["result"]["messageCount"],
            compact["result"]["afterMessages"]
        );
    } else {
        assert!(persisted["result"]["messageCount"].as_u64().unwrap() >= 5);
    }

    rpc.stop();
    provider.join().expect("mock provider thread");
}

#[test]
fn rpc_saves_failed_turn_after_write_for_session_resume() {
    let home = TempWorkspace::new("rpc-failed-turn-home");
    let cwd = TempWorkspace::new("rpc-failed-turn-cwd");
    let arguments = json!({"path": "saved.txt", "content": "kept"}).to_string();
    let tool_response = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{
            "delta": {"tool_calls": [{
                "index": 0,
                "id": "write-1",
                "function": {"name": "write", "arguments": arguments}
            }]},
            "finish_reason": "tool_calls"
        }]})
    );
    let (base_url, provider) = mock_openai_server(vec![tool_response]);
    let mut rpc = RpcProcess::start(&home, &cwd, &base_url);
    let started = rpc.request(1, "session/start", json!({"approvalMode": "auto"}));
    let session_id = &started["result"]["sessionId"];
    rpc.request(
        2,
        "turn/start",
        json!({"sessionId": session_id, "input": "write saved.txt"}),
    );
    assert_eq!(rpc.finish_turn()["state"], "failed");
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("saved.txt")).unwrap(),
        "kept"
    );
    rpc.stop();

    let mut resumed = RpcProcess::start(&home, &cwd, &base_url);
    let started = resumed.request(3, "session/start", json!({"resumeSessionId": session_id}));
    assert_eq!(started["result"]["messageCount"], 4);
    let history = resumed.request(4, "session/history", json!({"sessionId": session_id}));
    let messages = &history["result"]["messages"];
    assert_eq!(messages[2]["blocks"][0]["tool_use_id"], "write-1");
    assert_eq!(messages[2]["blocks"][0]["is_error"], false);
    assert_eq!(
        messages[3]["blocks"][0]["text"],
        "[rpi] Turn failed after running tools."
    );
    resumed.stop();
    provider.join().unwrap();
}
