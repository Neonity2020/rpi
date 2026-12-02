//! Black-box integration tests for the `Agent` runtime across tools, approval, and undo.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rpi::{
    Agent, AgentSettings, ApprovalMode, ChatRequest, ContentBlock, Error, PlainUi, Provider,
    Result, StreamEvent, StreamOutcome, Style, ToolContext, ToolRegistry, Usage,
};
use serde_json::json;

use common::workspace::TempWorkspace;

struct ScriptedProvider {
    script: Mutex<VecDeque<Vec<ContentBlock>>>,
}

impl ScriptedProvider {
    fn new(script: Vec<Vec<ContentBlock>>) -> Self {
        Self {
            script: Mutex::new(script.into()),
        }
    }
}

impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    fn stream(
        &self,
        _request: &ChatRequest<'_>,
        sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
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
        Ok(StreamOutcome {
            blocks,
            stop_reason: "stop".to_string(),
            usage: Usage {
                input_tokens: 12,
                output_tokens: 6,
                ..Usage::default()
            },
        })
    }
}

fn test_settings(approval: ApprovalMode) -> AgentSettings {
    AgentSettings {
        model: "test-model".to_string(),
        system: "integration test".to_string(),
        max_tokens: 256,
        temperature: 0.0,
        context_window: 128_000,
        auto_compact: true,
        conventions: Vec::new(),
        approval,
        max_retries: 1,
        max_steps: 32,
    }
}

#[test]
fn write_edit_read_and_undo_roundtrip_via_public_api() {
    let ws = TempWorkspace::new("agent-roundtrip");
    let provider = ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "t1".into(),
            name: "write".into(),
            input: json!({"path": "hello.txt", "content": "alpha\nbeta\n"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "t2".into(),
            name: "edit".into(),
            input: json!({
                "path": "hello.txt",
                "old_string": "beta",
                "new_string": "gamma"
            }),
        }],
        vec![ContentBlock::text("updated hello.txt")],
    ]);

    let mut agent = Agent::new(
        Arc::new(provider),
        ToolRegistry::builtin(false),
        test_settings(ApprovalMode::Auto),
        ToolContext::new(ws.path(), false),
    );
    let mut ui = PlainUi::new(Style::plain());

    let report = agent
        .run_turn("create and edit hello.txt", &mut ui)
        .unwrap();
    assert_eq!(report.steps, 3);
    assert_eq!(report.tool_calls, 2);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("hello.txt")).unwrap(),
        "alpha\ngamma\n"
    );
    assert_eq!(agent.undo_count(), 2);

    // Undo edit restores "alpha\nbeta\n", then undo write removes the file.
    agent.undo_last_edit().unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("hello.txt")).unwrap(),
        "alpha\nbeta\n"
    );
    agent.undo_last_edit().unwrap();
    assert!(!ws.path().join("hello.txt").exists());
}

#[test]
fn read_only_mode_blocks_mutating_tools_through_public_agent() {
    let ws = TempWorkspace::new("agent-readonly");
    let provider = ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "t1".into(),
            name: "write".into(),
            input: json!({"path": "blocked.txt", "content": "nope"}),
        }],
        vec![ContentBlock::text("could not write")],
    ]);

    let mut agent = Agent::new(
        Arc::new(provider),
        ToolRegistry::builtin(false),
        test_settings(ApprovalMode::ReadOnly),
        ToolContext::new(ws.path(), false),
    );
    let mut ui = PlainUi::new(Style::plain());

    assert!(!agent.tool_names().contains(&"write"));
    let report = agent.run_turn("try writing", &mut ui).unwrap();
    assert_eq!(report.tool_calls, 1);
    assert!(!ws.path().join("blocked.txt").exists());
}

#[test]
fn max_steps_stops_runaway_tool_loop_without_rolling_back() {
    let ws = TempWorkspace::new("agent-max-steps");
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "step1.txt", "content": "kept"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c2".into(),
            name: "write".into(),
            input: json!({"path": "step2.txt", "content": "should not run"}),
        }],
    ]));
    let mut settings = test_settings(ApprovalMode::Auto);
    settings.max_steps = 1;
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        settings,
        ToolContext::new(ws.path(), false),
    );
    let mut ui = PlainUi::new(rpi::ui::Style::plain());
    let report = agent.run_turn("loop", &mut ui).expect("graceful stop");
    assert_eq!(report.steps, 1);
    assert_eq!(report.tool_calls, 1);
    assert!(ws.path().join("step1.txt").exists());
    assert!(!ws.path().join("step2.txt").exists());
}

#[test]
fn provider_failure_after_write_keeps_tool_result_and_failure_marker() {
    let ws = TempWorkspace::new("agent-failed-write");
    let provider = ScriptedProvider::new(vec![vec![ContentBlock::ToolUse {
        id: "write-1".into(),
        name: "write".into(),
        input: json!({"path": "saved.txt", "content": "kept"}),
    }]]);
    let mut agent = Agent::new(
        Arc::new(provider),
        ToolRegistry::builtin(false),
        test_settings(ApprovalMode::Auto),
        ToolContext::new(ws.path(), false),
    );

    assert!(matches!(
        agent.run_turn("write saved.txt", &mut PlainUi::new(Style::plain())),
        Err(Error::Provider(_))
    ));
    assert_eq!(
        std::fs::read_to_string(ws.path().join("saved.txt")).unwrap(),
        "kept"
    );
    assert!(matches!(
        &agent.messages()[2].blocks[0],
        ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if tool_use_id == "write-1"
    ));
    assert!(
        agent
            .messages()
            .last()
            .unwrap()
            .text()
            .contains("Turn failed")
    );
}

#[test]
fn interrupted_tool_batch_records_completed_and_skipped_calls() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CancelAfterTool(Arc<AtomicBool>);

    impl rpi::Ui for CancelAfterTool {
        fn on_tool_result(
            &mut self,
            _name: &str,
            _outcome: &rpi::ToolOutcome,
            _elapsed: std::time::Duration,
        ) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let ws = TempWorkspace::new("agent-interrupted-write");
    let provider = ScriptedProvider::new(vec![vec![
        ContentBlock::ToolUse {
            id: "first".into(),
            name: "write".into(),
            input: json!({"path": "first.txt", "content": "kept"}),
        },
        ContentBlock::ToolUse {
            id: "second".into(),
            name: "write".into(),
            input: json!({"path": "second.txt", "content": "skipped"}),
        },
    ]]);
    let mut agent = Agent::new(
        Arc::new(provider),
        ToolRegistry::builtin(false),
        test_settings(ApprovalMode::Auto),
        ToolContext::new(ws.path(), false),
    );
    let mut ui = CancelAfterTool(agent.cancel_handle());

    assert!(matches!(
        agent.run_turn("write files", &mut ui),
        Err(Error::Cancelled)
    ));
    assert!(ws.path().join("first.txt").exists());
    assert!(!ws.path().join("second.txt").exists());
    assert!(matches!(
        agent.messages()[2].blocks.as_slice(),
        [
            ContentBlock::ToolResult { tool_use_id: first, is_error: false, .. },
            ContentBlock::ToolResult { tool_use_id: second, is_error: true, .. }
        ] if first == "first" && second == "second"
    ));
    assert!(
        agent
            .messages()
            .last()
            .unwrap()
            .text()
            .contains("Turn interrupted")
    );
}

#[test]
fn repeated_cancellation_does_not_start_additional_blocked_provider_workers() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    struct BlockingProvider {
        calls: AtomicUsize,
        entered: Sender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl Provider for BlockingProvider {
        fn name(&self) -> &str {
            "blocking"
        }

        fn stream(
            &self,
            _request: &ChatRequest<'_>,
            _sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<StreamOutcome> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            Ok(StreamOutcome {
                blocks: vec![ContentBlock::text("done")],
                stop_reason: "stop".into(),
                usage: Usage::default(),
            })
        }
    }

    struct SignalTurn(Sender<()>);

    impl rpi::Ui for SignalTurn {
        fn on_turn_start(&mut self) {
            self.0.send(()).unwrap();
        }
    }

    fn cancel(flag: Arc<AtomicBool>, started: Receiver<()>) {
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        flag.store(true, Ordering::SeqCst);
    }

    let ws = TempWorkspace::new("agent-provider-cancel");
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let provider = Arc::new(BlockingProvider {
        calls: AtomicUsize::new(0),
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });
    let mut agent = Agent::new(
        provider.clone(),
        ToolRegistry::builtin(false),
        test_settings(ApprovalMode::Ask),
        ToolContext::new(ws.path(), false),
    );

    std::thread::scope(|scope| {
        let flag = agent.cancel_handle();
        scope.spawn(move || cancel(flag, entered_rx));
        assert!(matches!(
            agent.run_turn("first", &mut PlainUi::new(Style::plain())),
            Err(Error::Cancelled)
        ));
        for _ in 0..2 {
            let (started_tx, started_rx) = channel();
            let flag = agent.cancel_handle();
            scope.spawn(move || {
                started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                flag.store(true, Ordering::SeqCst);
            });
            assert!(matches!(
                agent.run_turn("cancel while waiting", &mut SignalTurn(started_tx)),
                Err(Error::Cancelled)
            ));
        }
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert!(agent.messages().is_empty());
        release_tx.send(()).unwrap();
        agent
            .run_turn("after release", &mut PlainUi::new(Style::plain()))
            .unwrap();
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    });
}
