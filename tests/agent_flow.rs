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
