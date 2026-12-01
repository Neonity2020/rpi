//! JSONL RPC server used by editor and orchestrator integrations.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{Agent, AgentSettings};
use crate::approval::{ApprovalDecision, ApprovalMode, ApprovalRequest};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::provider::{self, Provider};
use crate::session::{Session, SessionSummary};
use crate::tools::{ToolContext, ToolOutcome, ToolRegistry};
use crate::ui::Ui;

const RESUME_VERSION: u32 = 1;

struct RpcSession {
    id: String,
    config: Config,
    session: Session,
    agent: Agent,
    persisted: usize,
}

struct DiscardUi;

impl Ui for DiscardUi {}

struct RpcRuntime {
    cwd: PathBuf,
    config: Config,
    session: Mutex<Option<Arc<Mutex<RpcSession>>>>,
    session_id: Mutex<Option<String>>,
    active_turn: Mutex<Option<String>>,
    cancel: Mutex<Option<Arc<AtomicBool>>>,
    approvals: Mutex<HashMap<String, Sender<ApprovalDecision>>>,
    output: Mutex<std::io::Stdout>,
    next_approval: AtomicU64,
}

impl RpcRuntime {
    fn write(&self, value: &Value) -> Result<()> {
        let mut output = self
            .output
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        serde_json::to_writer(&mut *output, value)?;
        output.write_all(b"\n")?;
        output.flush()?;
        Ok(())
    }

    fn respond(&self, id: Value, result: Value) -> Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn fail(&self, id: Value, code: i64, message: impl Into<String>) -> Result<()> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message.into()}
        }))
    }

    fn event(&self, method: &str, params: Value) -> Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }
}

struct RpcUi {
    runtime: Arc<RpcRuntime>,
    session_id: String,
    turn_id: String,
    next_tool_call: u64,
    active_tool_call_id: Option<String>,
}

impl RpcUi {
    fn emit(&self, event_type: &str, payload: Value) {
        let _ = self.runtime.event(
            "event",
            json!({
                "sessionId": self.session_id,
                "turnId": self.turn_id,
                "type": event_type,
                "payload": payload,
            }),
        );
    }
}

impl Ui for RpcUi {
    fn on_turn_start(&mut self) {
        self.emit("turn.started", json!({}));
    }

    fn on_text(&mut self, chunk: &str) {
        self.emit("text.delta", json!({"delta": chunk}));
    }

    fn on_thinking(&mut self, chunk: &str) {
        self.emit("reasoning.delta", json!({"delta": chunk}));
    }

    fn on_assistant_end(&mut self) {
        self.emit("assistant.messageEnded", json!({}));
    }

    fn on_tool_start(&mut self, name: &str, input: &Value) {
        self.next_tool_call += 1;
        let call_id = format!("{}:tool-{}", self.turn_id, self.next_tool_call);
        self.active_tool_call_id = Some(call_id.clone());
        self.emit(
            "tool.started",
            json!({"callId": call_id, "name": name, "input": input}),
        );
    }

    fn on_tool_result(&mut self, name: &str, outcome: &ToolOutcome, elapsed: Duration) {
        let call_id = self.active_tool_call_id.take().unwrap_or_else(|| {
            self.next_tool_call += 1;
            format!("{}:tool-{}", self.turn_id, self.next_tool_call)
        });
        self.emit(
            "tool.completed",
            json!({
                "callId": call_id,
                "name": name,
                "output": outcome.content,
                "isError": outcome.is_error,
                "diff": outcome.diff,
                "elapsedMs": elapsed.as_millis(),
            }),
        );
    }

    fn on_notice(&mut self, message: &str) {
        self.emit("notice", json!({"message": message}));
    }

    fn confirm_tool(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
        let request_id = format!(
            "approval-{}",
            self.runtime.next_approval.fetch_add(1, Ordering::Relaxed)
        );
        let (sender, receiver) = mpsc::channel();
        self.runtime
            .approvals
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(request_id.clone(), sender);
        if self
            .runtime
            .cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::SeqCst))
        {
            self.runtime
                .approvals
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&request_id);
            return ApprovalDecision::Cancel;
        }
        let mut payload = json!({
            "requestId": request_id,
            "tool": request.tool,
            "summary": request.summary,
            "diff": request.diff,
            "warnings": request.warnings,
            "highRisk": request.high_risk,
        });
        if let Some(call_id) = &self.active_tool_call_id {
            payload["callId"] = Value::String(call_id.clone());
        }
        self.emit("tool.approvalRequested", payload);
        receiver.recv().unwrap_or(ApprovalDecision::Cancel)
    }
}

/// Serve JSON-RPC 2.0 messages as newline-delimited JSON on stdin/stdout.
pub fn run(config: Config, cwd: &Path) -> Result<()> {
    let runtime = Arc::new(RpcRuntime {
        cwd: cwd.to_path_buf(),
        config,
        session: Mutex::new(None),
        session_id: Mutex::new(None),
        active_turn: Mutex::new(None),
        cancel: Mutex::new(None),
        approvals: Mutex::new(HashMap::new()),
        output: Mutex::new(std::io::stdout()),
        next_approval: AtomicU64::new(1),
    });
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                runtime.fail(Value::Null, -32700, format!("Parse error: {error}"))?;
                continue;
            }
        };
        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let Some(id) = id else {
            if method == "notifications/exit" {
                break;
            }
            continue;
        };
        if let Err(error) = handle_request(&runtime, id.clone(), method, params) {
            let code = match error {
                Error::Config(_) => -32602,
                _ => -32000,
            };
            runtime.fail(id, code, error.to_string())?;
        }
    }
    interrupt_active(&runtime);
    Ok(())
}

fn handle_request(runtime: &Arc<RpcRuntime>, id: Value, method: &str, params: Value) -> Result<()> {
    match method {
        "initialize" => runtime.respond(
            id,
            json!({
                "protocolVersion": 1,
                "serverInfo": {"name": "rpi", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {
                    "sessions": true,
                    "streaming": true,
                    "toolApproval": true,
                    "modelSwitch": true,
                    "sessionHistory": true,
                    "sessionUpdate": true,
                    "compaction": true,
                    "undo": true,
                },
                "provider": runtime.config.provider,
                "model": runtime.config.model,
                "baseUrl": runtime.config.effective_base_url(),
                "hasApiKey": runtime.config.api_key.is_some(),
                "allowShell": runtime.config.allow_shell,
            }),
        ),
        "session/list" => {
            let sessions = Session::list(&runtime.cwd)?;
            runtime.respond(
                id,
                json!({"sessions": sessions.iter().map(session_summary_json).collect::<Vec<_>>()}),
            )
        }
        "session/start" => start_session(runtime, id, params),
        "session/history" => session_history(runtime, id, params),
        "session/update" => update_session(runtime, id, params),
        "session/compact" => compact_session(runtime, id, params),
        "session/undo" => undo_session(runtime, id, params),
        "turn/start" => start_turn(runtime, id, params),
        "turn/interrupt" => interrupt_turn(runtime, id, params),
        "approval/respond" => respond_to_approval(runtime, id, params),
        "session/stop" => stop_session(runtime, id, params),
        "shutdown" => {
            interrupt_active(runtime);
            runtime.respond(id, json!({}))
        }
        _ => runtime.fail(id, -32601, format!("Method not found: {method}")),
    }
}

fn apply_provider_and_model(
    base: &Config,
    startup: &Config,
    provider_param: Option<&str>,
    model_param: Option<&str>,
) -> Result<(Config, bool)> {
    let target_provider = provider_param
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| base.provider.clone());
    let provider_changed = target_provider != base.provider;
    let mut next = if !provider_changed {
        base.clone()
    } else if target_provider == startup.provider {
        startup.clone()
    } else {
        let mut switched = Config {
            provider: target_provider,
            base_url: None,
            api_key: None,
            ..startup.clone()
        };
        if let Some(default_model) = crate::config::default_model(&switched.provider) {
            switched.model = default_model.to_string();
        }
        switched
    };
    if let Some(model) = model_param.map(str::trim).filter(|value| !value.is_empty()) {
        next.model = model.to_string();
    }
    next.validate()?;
    if provider_changed {
        next.apply_provider_key_fallback_with(|key| std::env::var(key).ok());
    }
    Ok((next, provider_changed))
}

fn start_session(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let mut slot = runtime
        .session
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if slot.is_some() {
        return runtime.fail(id, -32002, "This RPC process already owns a session.");
    }
    let (mut agent_config, _) = apply_provider_and_model(
        &runtime.config,
        &runtime.config,
        params.get("provider").and_then(Value::as_str),
        params.get("model").and_then(Value::as_str),
    )?;
    if let Some(mode) = params.get("approvalMode").and_then(Value::as_str) {
        agent_config.approval = ApprovalMode::parse(mode)?;
    }
    if let Some(allow_shell) = params.get("allowShell").and_then(Value::as_bool) {
        agent_config.allow_shell = allow_shell;
    }
    if let Some(load_conventions) = params.get("loadConventions").and_then(Value::as_bool) {
        agent_config.load_conventions = load_conventions;
    }
    let provider: Arc<dyn Provider> = provider::build(&agent_config)?.into();
    let resume_id = params.get("resumeSessionId").and_then(Value::as_str);
    let (session, messages) = match resume_id {
        Some(session_id) => match Session::load_by_id(&runtime.cwd, session_id)? {
            Some(loaded) => loaded,
            None => {
                return runtime.fail(id, -32004, format!("Session '{session_id}' was not found."));
            }
        },
        None => (
            Session::create(&runtime.cwd, &agent_config.model)?,
            Vec::new(),
        ),
    };
    let session_id = session.id.clone();
    let mut settings = AgentSettings::from_config(&agent_config, &runtime.cwd);
    if let Some(instructions) = params
        .get("systemInstructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        settings.system.push_str("\n\n");
        settings.system.push_str(instructions);
    }
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(agent_config.allow_shell),
        settings,
        ToolContext::new(&runtime.cwd, agent_config.allow_shell),
    );
    agent.set_messages(messages.clone());
    let message_count = messages.len();
    let cancel = agent.cancel_handle();
    let response_provider = agent_config.provider.clone();
    let response_model = agent_config.model.clone();
    let response_approval = agent_config.approval.to_string();
    let session_state = RpcSession {
        id: session_id.clone(),
        config: agent_config,
        session,
        agent,
        persisted: message_count,
    };
    *slot = Some(Arc::new(Mutex::new(session_state)));
    *runtime
        .session_id
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(session_id.clone());
    *runtime
        .cancel
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(cancel);
    runtime.respond(
        id,
        json!({
            "sessionId": session_id,
            "provider": response_provider,
            "model": response_model,
            "approvalMode": response_approval,
            "messageCount": message_count,
            "resumeCursor": {"schemaVersion": RESUME_VERSION, "sessionId": session_id},
        }),
    )
}

fn require_active_session_idle(
    runtime: &Arc<RpcRuntime>,
    id: &Value,
    session_id: &str,
) -> Result<Option<Arc<Mutex<RpcSession>>>> {
    if runtime
        .session_id
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_deref()
        != Some(session_id)
    {
        runtime.fail(id.clone(), -32004, "Session was not found.")?;
        return Ok(None);
    }
    let session = runtime
        .session
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(session) = session else {
        runtime.fail(id.clone(), -32004, "Session was not found.")?;
        return Ok(None);
    };
    if runtime
        .active_turn
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_some()
    {
        runtime.fail(id.clone(), -32005, "A turn is currently running.")?;
        return Ok(None);
    }
    Ok(Some(session))
}

fn session_history(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if session_id.is_empty() {
        return runtime.fail(id, -32602, "session/history requires a sessionId.");
    }
    let is_active = runtime
        .session_id
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_deref()
        == Some(session_id);
    if is_active {
        let session = runtime
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(session) = session {
            let guard = session.lock().unwrap_or_else(|error| error.into_inner());
            let stats = guard.agent.context_stats();
            let messages = guard.agent.messages();
            return runtime.respond(
                id,
                json!({
                    "sessionId": guard.id,
                    "messages": messages,
                    "messageCount": messages.len(),
                    "usage": guard.agent.usage(),
                    "context": {
                        "contextWindow": stats.context_window,
                        "effectiveTokens": stats.effective_tokens(),
                        "utilizationPct": stats.utilization_pct(),
                    },
                }),
            );
        }
    }
    match Session::load_by_id(&runtime.cwd, session_id)? {
        Some((loaded, messages)) => runtime.respond(
            id,
            json!({
                "sessionId": loaded.id,
                "messages": messages,
                "messageCount": messages.len(),
            }),
        ),
        None => runtime.fail(id, -32004, format!("Session '{session_id}' was not found.")),
    }
}

fn update_session(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(session) = require_active_session_idle(runtime, &id, session_id)? else {
        return Ok(());
    };
    let provider_param = params.get("provider").and_then(Value::as_str);
    let model_param = params.get("model").and_then(Value::as_str);
    let approval_param = params
        .get("approvalMode")
        .and_then(Value::as_str)
        .map(ApprovalMode::parse)
        .transpose()?;

    let mut guard = session.lock().unwrap_or_else(|error| error.into_inner());
    if provider_param.is_some() || model_param.is_some() {
        let (next_config, provider_changed) =
            apply_provider_and_model(&guard.config, &runtime.config, provider_param, model_param)?;
        if provider_changed {
            guard
                .agent
                .set_provider(provider::build(&next_config)?.into());
        }
        guard
            .agent
            .set_context_window(next_config.effective_context_window());
        guard.agent.set_model(next_config.model.clone());
        guard.config = next_config;
    }
    if let Some(mode) = approval_param {
        guard.config.approval = mode;
        guard.agent.set_approval_mode(mode);
    }
    let context_window = guard.agent.context_stats().context_window;
    runtime.respond(
        id,
        json!({
            "sessionId": guard.id,
            "provider": guard.config.provider,
            "model": guard.config.model,
            "approvalMode": guard.config.approval.to_string(),
            "contextWindow": context_window,
        }),
    )
}

fn compact_session(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(session) = require_active_session_idle(runtime, &id, session_id)? else {
        return Ok(());
    };
    let focus = params
        .get("focus")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let mut guard = session.lock().unwrap_or_else(|error| error.into_inner());
    let mut ui = DiscardUi;
    match guard.agent.compact(focus, &mut ui)? {
        Some(report) => {
            if let Err(error) = guard.session.append_compaction(guard.agent.messages()) {
                let _ = runtime.event(
                    "event",
                    json!({
                        "sessionId": guard.id,
                        "type": "notice",
                        "payload": {"message": format!("warning: session not saved: {error}")},
                    }),
                );
            } else {
                guard.persisted = guard.agent.messages().len();
            }
            runtime.respond(
                id,
                json!({
                    "compacted": true,
                    "beforeMessages": report.before_messages,
                    "afterMessages": report.after_messages,
                    "beforeTokens": report.before_tokens,
                    "afterTokens": report.after_tokens,
                    "prunedToolResults": report.pruned_tool_results,
                    "usedLlmSummary": report.used_llm_summary,
                }),
            )
        }
        None => runtime.respond(id, json!({"compacted": false})),
    }
}

fn undo_session(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(session) = require_active_session_idle(runtime, &id, session_id)? else {
        return Ok(());
    };
    let drop_only = params.get("drop").and_then(Value::as_bool).unwrap_or(false);
    let force = params
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let count = params
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;

    let mut guard = session.lock().unwrap_or_else(|error| error.into_inner());
    let mut reverted = Vec::new();
    if drop_only {
        reverted.push(guard.agent.drop_last_undo()?);
    } else {
        for _ in 0..count {
            reverted.push(guard.agent.undo_last_edit_with(force)?);
        }
    }
    runtime.respond(
        id,
        json!({
            "reverted": reverted,
            "remaining": guard.agent.undo_count(),
        }),
    )
}

fn start_turn(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let turn_id = params
        .get("turnId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "rpi-turn-{}",
                runtime.next_approval.fetch_add(1, Ordering::Relaxed)
            )
        });
    let input = params
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if input.trim().is_empty() {
        return runtime.fail(id, -32602, "turn/start requires a non-empty input.");
    }
    let model_override = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    {
        let slot = runtime
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if runtime
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref()
            != Some(session_id.as_str())
        {
            return runtime.fail(id, -32004, "Session was not found.");
        }
        if slot.is_none() {
            return runtime.fail(id, -32004, "Session was not found.");
        }
        let mut active_turn = runtime
            .active_turn
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if active_turn.is_some() {
            return runtime.fail(id, -32005, "A turn is already running.");
        }
        *active_turn = Some(turn_id.clone());
        if let Some(cancel) = runtime
            .cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            cancel.store(false, Ordering::SeqCst);
        }
    }
    runtime.respond(
        id,
        json!({
            "sessionId": session_id,
            "turnId": turn_id,
            "resumeCursor": {"schemaVersion": RESUME_VERSION, "sessionId": session_id},
        }),
    )?;
    let runtime = Arc::clone(runtime);
    thread::spawn(move || {
        let session = runtime
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .cloned();
        let Some(session) = session else { return };
        let (result, context_window) = {
            let mut session = session.lock().unwrap_or_else(|error| error.into_inner());
            if session.id != session_id {
                return;
            }
            if let Some(next_model) = model_override.as_deref()
                && next_model != session.agent.model()
            {
                session.config.model = next_model.to_string();
                let window = session.config.effective_context_window();
                session.agent.set_model(next_model);
                session.agent.set_context_window(window);
            }
            let start = session.agent.messages().len();
            let mut ui = RpcUi {
                runtime: Arc::clone(&runtime),
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                next_tool_call: 0,
                active_tool_call_id: None,
            };
            let result = session.agent.run_turn(&input, &mut ui);
            if let Ok(report) = &result {
                let persistence = if report.compacted {
                    session.session.append_compaction(session.agent.messages())
                } else {
                    session
                        .session
                        .append_all(&session.agent.messages()[start..])
                };
                match persistence {
                    Ok(()) => session.persisted = session.agent.messages().len(),
                    Err(error) => {
                        ui.on_notice(&format!("warning: session not saved: {error}"));
                    }
                }
            }
            let context_window = session.agent.context_stats().context_window;
            (result, context_window)
        };
        {
            let mut active_turn = runtime
                .active_turn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if active_turn.as_deref() == Some(turn_id.as_str()) {
                *active_turn = None;
            }
        }
        match result {
            Ok(report) => {
                let _ = runtime.event(
                    "event",
                    json!({
                        "sessionId": session_id,
                        "turnId": turn_id,
                        "type": "turn.completed",
                        "payload": {
                            "state": "completed",
                            "steps": report.steps,
                            "toolCalls": report.tool_calls,
                            "usage": report.usage,
                            "contextWindow": context_window,
                        },
                    }),
                );
            }
            Err(Error::Cancelled) => {
                let _ = runtime.event(
                    "event",
                    json!({
                        "sessionId": session_id,
                        "turnId": turn_id,
                        "type": "turn.completed",
                        "payload": {"state": "interrupted"},
                    }),
                );
            }
            Err(error) => {
                let _ = runtime.event(
                    "event",
                    json!({
                        "sessionId": session_id,
                        "turnId": turn_id,
                        "type": "turn.completed",
                        "payload": {"state": "failed", "reason": error.to_string()},
                    }),
                );
            }
        }
    });
    Ok(())
}

fn interrupt_turn(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let turn_id = params.get("turnId").and_then(Value::as_str);
    if runtime
        .session_id
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_deref()
        != Some(session_id)
    {
        return runtime.fail(id, -32004, "Session was not found.");
    }
    let matches_active = {
        let active_turn = runtime
            .active_turn
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        turn_id.is_none_or(|turn_id| active_turn.as_deref() == Some(turn_id))
    };
    if matches_active
        && let Some(cancel) = runtime
            .cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
    {
        cancel.store(true, Ordering::SeqCst);
        cancel_pending_approvals(runtime);
    }
    runtime.respond(id, json!({}))
}

fn respond_to_approval(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let request_id = params
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let decision = match params
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "accept" => ApprovalDecision::AllowOnce,
        "acceptForSession" | "acceptAlways" => ApprovalDecision::AllowToolForSession,
        "decline" => ApprovalDecision::Deny(None),
        "cancel" => ApprovalDecision::Cancel,
        other => return runtime.fail(id, -32602, format!("Unknown approval decision '{other}'.")),
    };
    let sender = runtime
        .approvals
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(request_id);
    let Some(sender) = sender else {
        return runtime.fail(id, -32004, "Approval request was not found.");
    };
    let _ = sender.send(decision);
    runtime.respond(id, json!({}))
}

fn stop_session(runtime: &Arc<RpcRuntime>, id: Value, params: Value) -> Result<()> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if runtime
        .session_id
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_deref()
        != Some(session_id)
    {
        return runtime.fail(id, -32004, "Session was not found.");
    }
    interrupt_active(runtime);
    *runtime
        .session
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    *runtime
        .session_id
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    *runtime
        .cancel
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    *runtime
        .active_turn
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    runtime.respond(id, json!({}))
}

fn cancel_pending_approvals(runtime: &Arc<RpcRuntime>) {
    let pending: Vec<Sender<ApprovalDecision>> = runtime
        .approvals
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .drain()
        .map(|(_, sender)| sender)
        .collect();
    for sender in pending {
        let _ = sender.send(ApprovalDecision::Cancel);
    }
}

fn interrupt_active(runtime: &Arc<RpcRuntime>) {
    if let Some(cancel) = runtime
        .cancel
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        cancel.store(true, Ordering::SeqCst);
    }
    cancel_pending_approvals(runtime);
}

fn session_summary_json(summary: &SessionSummary) -> Value {
    json!({
        "id": summary.id,
        "model": summary.model,
        "createdAt": summary.created,
        "messageCount": summary.message_count,
        "preview": summary.preview,
        "path": summary.path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_decisions_match_rpc_vocabulary() {
        assert_eq!(parse_approval("accept"), Some(ApprovalDecision::AllowOnce));
        assert_eq!(
            parse_approval("decline"),
            Some(ApprovalDecision::Deny(None))
        );
        assert_eq!(parse_approval("cancel"), Some(ApprovalDecision::Cancel));
    }

    fn parse_approval(value: &str) -> Option<ApprovalDecision> {
        match value {
            "accept" => Some(ApprovalDecision::AllowOnce),
            "decline" => Some(ApprovalDecision::Deny(None)),
            "cancel" => Some(ApprovalDecision::Cancel),
            _ => None,
        }
    }
}
