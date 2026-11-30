//! The agent loop: provider call → tool execution → repeat.
//!
//! One `run_turn` consumes a user message and drives the model until it stops
//! requesting tools. Every assistant message and every tool result is appended
//! to the in-memory transcript, which is also what the caller persists.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, Message, Usage};
use crate::provider::{ChatRequest, Provider, StreamEvent, StreamOutcome, ToolSpec};
use crate::tools::{ToolContext, ToolRegistry};
use crate::ui::Ui;

/// Model-facing knobs for one session.
#[derive(Clone, Debug)]
pub struct AgentSettings {
    pub model: String,
    pub system: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub max_steps: usize,
}

impl AgentSettings {
    pub fn from_config(config: &Config, cwd: &std::path::Path) -> Self {
        AgentSettings {
            model: config.model.clone(),
            system: config.effective_system_prompt(cwd),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            max_steps: config.max_steps,
        }
    }
}

/// Summary of one completed turn.
#[derive(Clone, Debug)]
pub struct TurnReport {
    /// Visible text accumulated across all provider calls in the turn.
    pub text: String,
    /// Provider round-trips used.
    pub steps: usize,
    /// Tool invocations executed.
    pub tool_calls: usize,
    /// Token usage for this turn only.
    pub usage: Usage,
    /// Wall-clock duration.
    pub elapsed: Duration,
}

/// Coordinator between provider, tools and transcript.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    settings: AgentSettings,
    ctx: ToolContext,
    messages: Vec<Message>,
    usage: Usage,
    cancel: Arc<AtomicBool>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        settings: AgentSettings,
        ctx: ToolContext,
    ) -> Self {
        Agent {
            provider,
            tools,
            settings,
            ctx,
            messages: Vec::new(),
            usage: Usage::default(),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Shared flag the Ctrl+C handler flips to abort the in-flight request.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Ask the in-flight request (if any) to stop. Safe to call from a signal
    /// handler thread.
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Clear a previous cancellation request.
    pub fn reset_cancel(&self) {
        self.cancel.store(false, Ordering::SeqCst);
    }

    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.settings.model = model.into();
    }

    pub fn system_prompt(&self) -> &str {
        &self.settings.system
    }

    pub fn tool_names(&self) -> Vec<&'static str> {
        self.tools.names()
    }

    /// Cumulative usage for the whole process.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Conversation so far, including tool results.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Rehydrate a previously persisted transcript (resume).
    pub fn set_messages(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }

    /// Drop everything after `len` messages (rollback after a failed turn).
    pub fn truncate_messages(&mut self, len: usize) {
        if len < self.messages.len() {
            self.messages.truncate(len);
        }
    }

    /// Drop the conversation but keep the tool/model configuration.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.usage = Usage::default();
    }

    /// Approximate size of the transcript in tokens (~4 bytes per token).
    pub fn estimated_tokens(&self) -> u64 {
        let bytes: usize = self
            .messages
            .iter()
            .map(|message| {
                message
                    .blocks
                    .iter()
                    .map(|block| match block {
                        ContentBlock::Text { text } => text.len(),
                        ContentBlock::Thinking { text } => text.len(),
                        ContentBlock::ToolUse { name, input, .. } => {
                            name.len() + input.to_string().len()
                        }
                        ContentBlock::ToolResult { content, .. } => content.len(),
                    })
                    .sum::<usize>()
            })
            .sum();
        (bytes / 4) as u64
    }

    /// Run one user turn to completion.
    ///
    /// If the request is cancelled (Ctrl+C) the transcript is rolled back to
    /// where it was before the turn, so the next request never carries a
    /// dangling `tool_use` without its result.
    pub fn run_turn(&mut self, input: &str, ui: &mut dyn Ui) -> Result<TurnReport> {
        if input.trim().is_empty() {
            return Err(Error::Provider("prompt is empty".to_string()));
        }
        let turn_start = self.messages.len();
        self.cancel.store(false, Ordering::SeqCst);
        let started = Instant::now();
        let usage_before = self.usage;
        self.messages.push(Message::user(input));

        let specs = self.tools.specs();
        let mut transcript = String::new();
        let mut steps = 0usize;
        let mut tool_calls = 0usize;

        loop {
            if steps >= self.settings.max_steps {
                self.messages.truncate(turn_start);
                return Err(Error::Provider(format!(
                    "gave up after {} provider round-trips without a final answer",
                    self.settings.max_steps
                )));
            }
            steps += 1;

            let request = OwnedRequest {
                model: self.settings.model.clone(),
                system: self.settings.system.clone(),
                messages: self.messages.clone(),
                tools: specs.clone(),
                max_tokens: self.settings.max_tokens,
                temperature: self.settings.temperature,
            };
            let outcome = match self.call_provider(request, ui, &mut transcript) {
                Ok(outcome) => outcome,
                Err(error) => {
                    ui.on_assistant_end();
                    self.messages.truncate(turn_start);
                    return Err(error);
                }
            };
            ui.on_assistant_end();
            self.usage.add(outcome.usage);

            let calls: Vec<(String, String, Value)> = outcome
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();
            self.messages.push(Message::assistant(outcome.blocks));

            if calls.is_empty() {
                return Ok(TurnReport {
                    text: transcript,
                    steps,
                    tool_calls,
                    usage: Usage {
                        input_tokens: self
                            .usage
                            .input_tokens
                            .saturating_sub(usage_before.input_tokens),
                        output_tokens: self
                            .usage
                            .output_tokens
                            .saturating_sub(usage_before.output_tokens),
                    },
                    elapsed: started.elapsed(),
                });
            }

            let mut results = Vec::with_capacity(calls.len());
            for (id, name, input) in calls {
                tool_calls += 1;
                ui.on_tool_start(&name, &input);
                let tool_started = Instant::now();
                let result = self.tools.run(&name, &input, &self.ctx);
                ui.on_tool_result(&name, &result, tool_started.elapsed());
                results.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: result.content,
                    is_error: result.is_error,
                });
            }
            self.messages.push(Message::tool_results(results));
        }
    }

    /// Run one provider call on a worker thread so Ctrl+C can interrupt it.
    ///
    /// The worker is detached: when the turn is cancelled the receiver is
    /// dropped, the worker's next `sink` call returns `false`, and the
    /// provider stops. A worker blocked on a silent socket lingers until the
    /// HTTP read timeout, but it never blocks the REPL or the next turn.
    fn call_provider(
        &self,
        request: OwnedRequest,
        ui: &mut dyn Ui,
        transcript: &mut String,
    ) -> Result<StreamOutcome> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let provider = Arc::clone(&self.provider);
        let cancelled = Arc::clone(&self.cancel);
        let (sender, receiver) = mpsc::sync_channel::<WorkerMessage>(128);

        std::thread::Builder::new()
            .name("rpi-provider".to_string())
            .spawn(move || {
                let chat = ChatRequest {
                    model: &request.model,
                    system: &request.system,
                    messages: &request.messages,
                    tools: &request.tools,
                    max_tokens: request.max_tokens,
                    temperature: request.temperature,
                };
                let mut sink = |event: StreamEvent| {
                    if cancelled.load(Ordering::SeqCst) {
                        return false;
                    }
                    sender.send(WorkerMessage::Event(event)).is_ok()
                };
                let outcome = provider.stream(&chat, &mut sink);
                let _ = sender.send(WorkerMessage::Finished(outcome));
            })
            .map_err(|e| Error::Provider(format!("cannot start provider worker: {e}")))?;

        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(WorkerMessage::Event(event)) => dispatch_event(ui, transcript, event),
                Ok(WorkerMessage::Finished(outcome)) => return outcome,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Provider(
                        "provider worker exited without returning a result".to_string(),
                    ));
                }
            }
        }
    }
}

/// A provider request owned end-to-end, so it can move to a worker thread.
struct OwnedRequest {
    model: String,
    system: String,
    messages: Vec<Message>,
    tools: Vec<ToolSpec>,
    max_tokens: u32,
    temperature: f64,
}

enum WorkerMessage {
    Event(StreamEvent),
    Finished(Result<StreamOutcome>),
}

fn dispatch_event(ui: &mut dyn Ui, transcript: &mut String, event: StreamEvent) {
    match event {
        StreamEvent::Text(text) => {
            ui.on_text(&text);
            transcript.push_str(&text);
        }
        StreamEvent::Thinking(text) => ui.on_thinking(&text),
        StreamEvent::ToolUseStart { .. } | StreamEvent::ToolUseArgs { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::temp_workspace;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Provider that replays a fixed script of outcomes.
    struct ScriptedProvider {
        script: Mutex<VecDeque<Vec<ContentBlock>>>,
        requests: Mutex<Vec<Vec<Message>>>,
    }

    impl ScriptedProvider {
        fn new(script: Vec<Vec<ContentBlock>>) -> Self {
            ScriptedProvider {
                script: Mutex::new(script.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        fn stream(
            &self,
            request: &ChatRequest<'_>,
            sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<crate::provider::StreamOutcome> {
            self.requests
                .lock()
                .unwrap()
                .push(request.messages.to_vec());
            let blocks = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Error::Provider("script exhausted".to_string()))?;
            for block in &blocks {
                if let ContentBlock::Text { text } = block
                    && !sink(StreamEvent::Text(text.clone()))
                {
                    return Err(Error::Cancelled);
                }
            }
            Ok(crate::provider::StreamOutcome {
                blocks,
                stop_reason: "stop".to_string(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                },
            })
        }
    }

    fn settings() -> AgentSettings {
        AgentSettings {
            model: "test-model".to_string(),
            system: "you are a test".to_string(),
            max_tokens: 100,
            temperature: 0.0,
            max_steps: 8,
        }
    }

    #[test]
    fn executes_tool_calls_then_answers() {
        let ws = temp_workspace("agent-loop");
        std::fs::write(ws.path().join("a.txt"), "content\n").unwrap();
        let provider = ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "a.txt"}),
            }],
            vec![ContentBlock::text("the file says content")],
        ]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );

        let report = agent
            .run_turn(
                "what is in a.txt?",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();
        assert_eq!(report.steps, 2);
        assert_eq!(report.tool_calls, 1);
        assert!(report.text.contains("the file says content"));
        assert_eq!(report.usage.input_tokens, 20);

        // user, assistant(tool_use), user(tool_result), assistant(text)
        let messages = agent.messages();
        assert_eq!(messages.len(), 4);
        match &messages[2].blocks[0] {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_use_id, "c1");
                assert!(content.contains("content"));
                assert!(!is_error);
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn stops_when_the_model_answers_directly() {
        let ws = temp_workspace("agent-direct");
        let provider = ScriptedProvider::new(vec![vec![ContentBlock::text("hello!")]]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let report = agent
            .run_turn(
                "hi",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();
        assert_eq!(report.steps, 1);
        assert_eq!(agent.messages().len(), 2);
    }

    #[test]
    fn max_steps_is_enforced() {
        let ws = temp_workspace("agent-maxsteps");
        let looping: Vec<Vec<ContentBlock>> = (0..20)
            .map(|index| {
                vec![ContentBlock::ToolUse {
                    id: format!("c{index}"),
                    name: "ls".into(),
                    input: json!({}),
                }]
            })
            .collect();
        let mut settings = settings();
        settings.max_steps = 3;
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(looping)),
            ToolRegistry::builtin(false),
            settings,
            ToolContext::new(ws.path(), false),
        );
        let err = agent
            .run_turn(
                "loop",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("gave up after 3"), "{err}");
    }

    /// Emits text forever until the consumer stops asking for more.
    struct EndlessProvider;

    impl Provider for EndlessProvider {
        fn name(&self) -> &str {
            "endless"
        }

        fn stream(
            &self,
            _request: &ChatRequest<'_>,
            sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<crate::provider::StreamOutcome> {
            loop {
                if !sink(StreamEvent::Text("tick".to_string())) {
                    return Err(Error::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Discards every UI event.
    struct QuietUi;

    impl Ui for QuietUi {}

    #[test]
    fn ctrl_c_cancels_the_turn_and_rolls_back_the_transcript() {
        let ws = temp_workspace("agent-cancel");
        let mut agent = Agent::new(
            Arc::new(EndlessProvider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let cancel = agent.cancel_handle();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::SeqCst);
        });

        let error = agent.run_turn("never finishes", &mut QuietUi).unwrap_err();
        canceller.join().unwrap();

        assert!(matches!(error, Error::Cancelled), "{error}");
        assert!(
            agent.messages().is_empty(),
            "a cancelled turn must not leave a dangling user message"
        );
        assert_eq!(agent.usage().total(), 0);
    }

    #[test]
    fn provider_errors_also_roll_back_the_turn() {
        let ws = temp_workspace("agent-error-rollback");
        // Empty script: the first request fails with "script exhausted".
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![])),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let error = agent.run_turn("hi", &mut QuietUi).unwrap_err();
        assert!(error.to_string().contains("script exhausted"), "{error}");
        assert!(agent.messages().is_empty());
    }

    #[test]
    fn cancel_flag_is_cleared_at_the_start_of_each_turn() {
        let ws = temp_workspace("agent-cancel-reset");
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![vec![ContentBlock::text("ok")]])),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent.request_cancel();
        let report = agent.run_turn("hi", &mut QuietUi).unwrap();
        assert_eq!(report.steps, 1);
        assert_eq!(agent.messages().len(), 2);
    }

    #[test]
    fn empty_prompt_is_rejected_before_any_request() {
        let ws = temp_workspace("agent-empty");
        let provider = ScriptedProvider::new(vec![]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let err = agent
            .run_turn(
                "   ",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "{err}");
        assert!(agent.messages().is_empty());
    }

    #[test]
    fn provider_receives_growing_transcript() {
        let ws = temp_workspace("agent-transcript");
        let provider = ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "ls".into(),
                input: json!({}),
            }],
            vec![ContentBlock::text("done")],
        ]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent
            .run_turn(
                "go",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();

        // The second request must already contain the tool result.
        let provider = ScriptedProvider::new(vec![vec![ContentBlock::text("done")]]);
        let mut fresh = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        fresh.set_messages(agent.messages().to_vec());
        let report = fresh
            .run_turn(
                "again",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();
        assert_eq!(report.steps, 1);
        // 4 rehydrated messages + the new user turn + the final answer.
        assert_eq!(fresh.messages().len(), 6);
    }
}
