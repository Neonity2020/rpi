use super::*;
use crate::approval::{ApprovalDecision, ApprovalRequest};
use crate::error::{Error, Result};
use crate::model::ContentBlock;
use crate::provider::{ChatRequest, StreamEvent, StreamOutcome};
use crate::tools::test_support::temp_workspace;
use crate::ui::Ui;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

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
                ..Usage::default()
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
        context_window: 128_000,
        auto_compact: true,
        conventions: Vec::new(),
        approval: ApprovalMode::Auto,
        max_retries: 2,
        max_steps: 32,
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
fn submitted_turn_preserves_cancellation_received_before_execution() {
    let ws = temp_workspace("agent-cancel-before-start");
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ContentBlock::text("ok")]]));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        settings(),
        ToolContext::new(ws.path(), false),
    );
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let result = agent.run_turn_with_cancel("cancelled prompt", &mut QuietUi, cancel);
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(agent.messages().is_empty());

    let report = agent.run_turn("next prompt", &mut QuietUi).unwrap();
    assert_eq!(report.text, "ok");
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

#[test]
fn manual_compact_summarizes_earlier_turns_and_preserves_recent_turn() {
    let ws = temp_workspace("agent-compact");
    let provider = ScriptedProvider::new(vec![vec![ContentBlock::text(
        "Goal: inspect a.txt and continue with b.txt.",
    )]]);
    let mut agent = Agent::new(
        Arc::new(provider),
        ToolRegistry::builtin(false),
        settings(),
        ToolContext::new(ws.path(), false),
    );
    agent.set_messages(vec![
        Message::user("first turn"),
        Message::assistant(vec![ContentBlock::text("first reply")]),
        Message::user("recent turn"),
        Message::assistant(vec![ContentBlock::text("recent reply")]),
    ]);

    let report = agent
        .compact(Some("b.txt"), &mut QuietUi)
        .unwrap()
        .expect("compaction report");
    assert!(report.used_llm_summary);
    assert_eq!(report.before_messages, 4);
    assert_eq!(report.after_messages, 4);
    assert!(agent.messages()[0].text().contains("inspect a.txt"));
    assert_eq!(agent.messages()[2].text(), "recent turn");
    assert_eq!(agent.messages()[3].text(), "recent reply");
}

#[test]
fn auto_governance_prunes_old_tool_results_and_compacts_when_over_budget() {
    let ws = temp_workspace("agent-autogov");
    let mut cfg = settings();
    cfg.context_window = 4096;
    cfg.max_tokens = 256;

    // Response 1: compaction summary; Response 2: final answer for the new turn.
    let provider = ScriptedProvider::new(vec![
        vec![ContentBlock::text("Condensed earlier work.")],
        vec![ContentBlock::text("all done")],
    ]);
    let mut agent = Agent::new(
        Arc::new(provider),
        ToolRegistry::builtin(false),
        cfg,
        ToolContext::new(ws.path(), false),
    );

    let huge_output = "line of output\n".repeat(900); // ~13.5KB -> > 3000 tokens
    agent.set_messages(vec![
        Message::user("step 1"),
        Message::assistant(vec![ContentBlock::ToolUse {
            id: "t1".into(),
            name: "read".into(),
            input: json!({"path": "big.txt"}),
        }]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "t1".into(),
            content: huge_output,
            is_error: false,
        }]),
        Message::assistant(vec![ContentBlock::text("read big.txt")]),
        Message::user("step 2"),
        Message::assistant(vec![ContentBlock::text("ok 2")]),
    ]);

    let report = agent.run_turn("final question", &mut QuietUi).unwrap();
    assert!(report.compacted);
    assert!(report.text.contains("all done"));
    assert!(
        agent.messages()[0]
            .text()
            .contains("Condensed earlier work")
    );
}

#[test]
fn cancelled_turn_after_auto_compact_restores_original_messages() {
    let ws = temp_workspace("agent-gov-cancel");
    let mut cfg = settings();
    cfg.context_window = 4096;
    cfg.max_tokens = 256;

    // First call (auto-compaction summary) succeeds, second call (endless) cancels.
    struct CompactThenEndless {
        calls: Mutex<usize>,
    }
    impl Provider for CompactThenEndless {
        fn name(&self) -> &str {
            "compact-then-endless"
        }
        fn stream(
            &self,
            _request: &ChatRequest<'_>,
            sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<StreamOutcome> {
            let mut count = self.calls.lock().unwrap();
            *count += 1;
            if *count == 1 {
                return Ok(StreamOutcome {
                    blocks: vec![ContentBlock::text("summary")],
                    stop_reason: "stop".into(),
                    usage: Usage::default(),
                });
            }
            loop {
                if !sink(StreamEvent::Text("tick".into())) {
                    return Err(Error::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    let mut agent = Agent::new(
        Arc::new(CompactThenEndless {
            calls: Mutex::new(0),
        }),
        ToolRegistry::builtin(false),
        cfg,
        ToolContext::new(ws.path(), false),
    );
    let original = vec![
        Message::user("old turn"),
        Message::assistant(vec![ContentBlock::text("word ".repeat(3500))]),
        Message::user("second turn"),
        Message::assistant(vec![ContentBlock::text("reply 2")]),
    ];
    agent.set_messages(original.clone());

    let cancel = agent.cancel_handle();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel.store(true, Ordering::SeqCst);
    });
    let err = agent.run_turn("new turn", &mut QuietUi).unwrap_err();
    canceller.join().unwrap();
    assert!(matches!(err, Error::Cancelled), "{err}");
    assert_eq!(agent.messages(), original.as_slice());
}

#[test]
fn manual_compact_degrades_to_deterministic_summary_when_provider_fails() {
    let ws = temp_workspace("agent-compact-fallback");
    // Empty script causes the summarizer call to return an error.
    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![])),
        ToolRegistry::builtin(false),
        settings(),
        ToolContext::new(ws.path(), false),
    );
    agent.set_messages(vec![
        Message::user("fix parser bug"),
        Message::assistant(vec![ContentBlock::text("checked parser.rs")]),
        Message::user("recent turn"),
        Message::assistant(vec![ContentBlock::text("recent reply")]),
    ]);

    let report = agent
        .compact(None, &mut QuietUi)
        .unwrap()
        .expect("fallback compaction");
    assert!(!report.used_llm_summary);
    assert_eq!(report.pruned_tool_results, 0);
    assert!(
        agent.messages()[0]
            .text()
            .contains("Original user goal: fix parser bug")
    );
    assert!(agent.messages()[0].text().contains("checked parser.rs"));
    assert_eq!(agent.messages()[2].text(), "recent turn");
}

#[test]
fn auto_compact_runs_at_most_once_per_turn() {
    let ws = temp_workspace("agent-compact-once");
    let mut cfg = settings();
    cfg.context_window = 4096;
    cfg.max_tokens = 256;

    // If auto-compact triggered twice in one turn, this 3-entry script would
    // be exhausted or record two summary calls instead of one.
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::text("summary 1")],
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "ls".into(),
            input: json!({}),
        }],
        vec![ContentBlock::text("final answer")],
    ]));
    let mut agent = Agent::new(
        provider.clone(),
        ToolRegistry::builtin(false),
        cfg,
        ToolContext::new(ws.path(), false),
    );
    agent.set_messages(vec![
        Message::user("initial goal"),
        Message::assistant(vec![ContentBlock::text("word ".repeat(3500))]),
        Message::user("second turn"),
        Message::assistant(vec![ContentBlock::text("ok")]),
    ]);

    let report = agent
        .run_turn("run tool then answer", &mut QuietUi)
        .unwrap();
    assert!(report.compacted);
    assert_eq!(report.text, "final answer");
    // Exactly 3 provider calls: 1 summary + 1 tool step + 1 final step.
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
}

#[test]
fn read_only_mode_omits_and_blocks_mutating_tools() {
    let ws = temp_workspace("agent-ro");
    let mut cfg = settings();
    cfg.approval = ApprovalMode::ReadOnly;

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "x.txt", "content": "nope"}),
        }],
        vec![ContentBlock::text("stopped")],
    ]));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(true),
        cfg,
        ToolContext::new(ws.path(), true),
    );
    assert!(!agent.tool_names().contains(&"write"));
    assert!(!agent.tool_names().contains(&"edit"));
    assert!(!agent.tool_names().contains(&"bash"));

    agent.run_turn("write x.txt", &mut QuietUi).unwrap();
    assert!(!ws.path().join("x.txt").exists());
    match &agent.messages()[2].blocks[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(*is_error);
            assert!(content.contains("read-only mode"), "{content}");
        }
        other => panic!("unexpected block: {other:?}"),
    }
}

#[test]
fn ask_mode_respects_allow_deny_always_and_forces_high_risk_reconfirm() {
    use std::collections::VecDeque;

    struct ScriptedConfirmUi {
        decisions: VecDeque<ApprovalDecision>,
        seen_requests: Vec<ApprovalRequest>,
    }
    impl Ui for ScriptedConfirmUi {
        fn confirm_tool(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
            self.seen_requests.push(request.clone());
            self.decisions
                .pop_front()
                .unwrap_or(ApprovalDecision::Deny(None))
        }
    }

    let ws = temp_workspace("agent-ask");
    let mut cfg = settings();
    cfg.approval = ApprovalMode::Ask;
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "a.txt", "content": "one"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c2".into(),
            name: "write".into(),
            input: json!({"path": "b.txt", "content": "two"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c3".into(),
            name: "write".into(),
            input: json!({"path": "../outside.txt", "content": "bad"}),
        }],
        vec![ContentBlock::text("done")],
    ]));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        cfg,
        ToolContext::new(ws.path(), false),
    );
    let mut ui = ScriptedConfirmUi {
        decisions: VecDeque::from([
            ApprovalDecision::AllowToolForSession,
            ApprovalDecision::Deny(None),
        ]),
        seen_requests: Vec::new(),
    };

    agent.run_turn("write files", &mut ui).unwrap();
    assert!(ws.path().join("a.txt").exists());
    assert!(ws.path().join("b.txt").exists());
    assert!(!ws.path().parent().unwrap().join("outside.txt").exists());
    // c2 skipped confirm because of AllowToolForSession; c3 forced confirm due to high_risk.
    assert_eq!(ui.seen_requests.len(), 2);
    assert!(!ui.seen_requests[0].high_risk);
    assert!(ui.seen_requests[1].high_risk);
}

#[test]
fn undo_reverts_write_and_edit_and_rejects_external_modification() {
    let ws = temp_workspace("agent-undo");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "u.txt", "content": "v1\n"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c2".into(),
            name: "edit".into(),
            input: json!({"path": "u.txt", "old_string": "v1", "new_string": "v2"}),
        }],
        vec![ContentBlock::text("done")],
    ]));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        settings(),
        ToolContext::new(ws.path(), false),
    );
    agent
        .run_turn("create and edit u.txt", &mut QuietUi)
        .unwrap();
    assert_eq!(agent.undo_count(), 2);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("u.txt")).unwrap(),
        "v2\n"
    );

    // External edit must block /undo.
    std::fs::write(ws.path().join("u.txt"), "external\n").unwrap();
    let err = agent.undo_last_edit().unwrap_err().to_string();
    assert!(err.contains("modified externally"), "{err}");

    // Restore expected content so both undo steps succeed cleanly.
    std::fs::write(ws.path().join("u.txt"), "v2\n").unwrap();
    agent.undo_last_edit().unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("u.txt")).unwrap(),
        "v1\n"
    );
    agent.undo_last_edit().unwrap();
    assert!(!ws.path().join("u.txt").exists());
}

#[test]
fn transient_http_error_retries_and_succeeds() {
    struct FlakyProvider {
        calls: std::sync::Mutex<usize>,
    }
    impl Provider for FlakyProvider {
        fn name(&self) -> &str {
            "flaky"
        }
        fn stream(
            &self,
            _request: &ChatRequest<'_>,
            sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<StreamOutcome> {
            let mut n = self.calls.lock().unwrap();
            *n += 1;
            if *n == 1 {
                return Err(Error::TransientHttp {
                    message: "429 Too Many Requests".into(),
                    retry_after: Some(Duration::from_millis(10)),
                });
            }
            sink(StreamEvent::Text("recovered".into()));
            Ok(StreamOutcome {
                blocks: vec![ContentBlock::text("recovered")],
                stop_reason: "stop".into(),
                usage: Usage::default(),
            })
        }
    }

    let ws = temp_workspace("agent-retry");
    let mut agent = Agent::new(
        Arc::new(FlakyProvider {
            calls: std::sync::Mutex::new(0),
        }),
        ToolRegistry::builtin(false),
        settings(),
        ToolContext::new(ws.path(), false),
    );
    let report = agent.run_turn("hi", &mut QuietUi).unwrap();
    assert_eq!(report.text, "recovered");
}

#[test]
fn ctrl_c_cancels_running_bash_tool_and_retains_result() {
    let ws = temp_workspace("agent-cancel-bash");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "bash".into(),
            input: json!({"command": "sleep 30", "timeout_ms": 20000}),
        }],
        vec![ContentBlock::text("unreachable")],
    ]));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(true),
        settings(),
        ToolContext::new(ws.path(), true),
    );
    let cancel = agent.cancel_handle();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        cancel.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let err = agent.run_turn("sleep", &mut QuietUi).unwrap_err();
    canceller.join().unwrap();

    assert!(matches!(err, Error::Cancelled), "{err}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(
        &agent.messages()[2].blocks[0],
        ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "c1"
    ));
    assert!(agent.failed_turn_recorded());
}

#[test]
fn undo_hardening_skips_noop_supports_force_and_drop_and_clear_resets_approvals() {
    let ws = temp_workspace("agent-undo-hardening");
    std::fs::write(ws.path().join("same.txt"), "unchanged\n").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "same.txt", "content": "unchanged\n"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c2".into(),
            name: "write".into(),
            input: json!({"path": "first.txt", "content": "v1\n"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c3".into(),
            name: "edit".into(),
            input: json!({"path": "first.txt", "old_string": "v1", "new_string": "v2"}),
        }],
        vec![ContentBlock::text("done")],
    ]));
    let mut cfg = settings();
    cfg.approval = ApprovalMode::Ask;
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        cfg,
        ToolContext::new(ws.path(), false),
    );

    struct AlwaysAllowUi;
    impl Ui for AlwaysAllowUi {
        fn confirm_tool(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
            ApprovalDecision::AllowToolForSession
        }
    }
    agent.run_turn("edits", &mut AlwaysAllowUi).unwrap();
    // `same.txt` was a no-op write, so only `first.txt` write + edit were pushed.
    assert_eq!(agent.undo_count(), 2);
    assert_eq!(agent.always_allowed_tools(), vec!["edit", "write"]);

    // External modification blocks normal undo, drop removes top entry so earlier entry succeeds.
    std::fs::write(ws.path().join("first.txt"), "external\n").unwrap();
    assert!(agent.undo_last_edit().is_err());
    assert!(agent.drop_last_undo().unwrap().contains("dropped"));
    assert_eq!(agent.undo_count(), 1);
    // Force undo removes `first.txt` even though it was externally modified.
    assert!(agent.undo_last_edit_with(true).unwrap().contains("removed"));
    assert!(!ws.path().join("first.txt").exists());

    agent.clear();
    assert!(agent.always_allowed_tools().is_empty());
    assert_eq!(agent.undo_count(), 0);
}

#[test]
fn approval_cancel_aborts_and_rolls_back_turn() {
    let ws = temp_workspace("agent-approval-cancel");
    let mut cfg = settings();
    cfg.approval = ApprovalMode::Ask;
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ContentBlock::ToolUse {
        id: "c1".into(),
        name: "write".into(),
        input: json!({"path": "a.txt", "content": "hello"}),
    }]]));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        cfg,
        ToolContext::new(ws.path(), false),
    );
    struct CancelUi;
    impl Ui for CancelUi {
        fn confirm_tool(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
            ApprovalDecision::Cancel
        }
    }
    let err = agent.run_turn("write a.txt", &mut CancelUi).unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err}");
    assert!(agent.messages().is_empty());
    assert!(!ws.path().join("a.txt").exists());
}
