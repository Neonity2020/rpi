use super::commands::parse_undo_args;
use super::*;
use crate::agent::AgentSettings;
use crate::approval::ApprovalMode;
use crate::model::{ContentBlock, Message, Usage};
use crate::provider::{ChatRequest, Provider, StreamEvent, StreamOutcome};
use crate::tools::test_support::temp_workspace;
use crate::tools::{ToolContext, ToolRegistry};

fn command(
    text: &str,
    agent: &mut Agent,
    session: &mut Session,
    ui: &mut dyn Ui,
    config: &Config,
    persisted: &mut usize,
) -> Result<bool> {
    dispatch_command(text, agent, session, ui, config, persisted)
}

struct DummyProvider;

impl Provider for DummyProvider {
    fn name(&self) -> &str {
        "dummy"
    }

    fn stream(
        &self,
        _request: &ChatRequest<'_>,
        _sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
        Ok(StreamOutcome {
            blocks: vec![ContentBlock::text("ok")],
            stop_reason: "stop".into(),
            usage: Usage::default(),
        })
    }
}

#[derive(Default)]
struct RecordingUi {
    notices: Vec<String>,
}

impl Ui for RecordingUi {
    fn on_notice(&mut self, message: &str) {
        self.notices.push(message.to_string());
    }
}

#[test]
fn slash_commands_update_state_and_reflect_live_model() {
    let ws = temp_workspace("interactive");
    let sessions_dir = ws.path().join("sessions");
    let config = Config {
        model: "initial-model".into(),
        ..Config::default()
    };
    let settings = AgentSettings::from_config(&config, ws.path());
    let mut agent = Agent::new(
        std::sync::Arc::new(DummyProvider),
        ToolRegistry::builtin(false),
        settings,
        ToolContext::new(ws.path(), false),
    );
    agent.set_messages(vec![Message::user("hello")]);
    let mut session = Session::create_in(&sessions_dir, ws.path(), &config.model).unwrap();
    let initial_id = session.id.clone();
    let mut persisted = 1usize;
    let mut ui = RecordingUi::default();

    assert!(
        command(
            "/model next-model",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert_eq!(agent.model(), "next-model");

    assert!(
        command(
            "/config",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(
        ui.notices.iter().any(|n| n.contains("model=next-model")),
        "{:?}",
        ui.notices
    );

    assert!(
        command(
            "/tools",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(ui.notices.last().unwrap().contains("read"));

    assert!(
        command(
            "/session",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(ui.notices.last().unwrap().contains("messages: 1"));

    assert!(
        command(
            "/usage",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(ui.notices.last().unwrap().contains("1 messages"));

    assert!(
        command(
            "/bogus",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(ui.notices.last().unwrap().contains("unknown command"));

    assert!(
        command(
            "/clear",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert_eq!(persisted, 0);
    assert!(agent.messages().is_empty());
    assert_ne!(session.id, initial_id);

    assert!(
        !command(
            "/exit",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
}

#[test]
fn context_conventions_and_compact_commands_work() {
    let ws = temp_workspace("interactive-ctx");
    let sessions_dir = ws.path().join("sessions");
    std::fs::write(ws.path().join("AGENTS.md"), "always run cargo test").unwrap();

    let config = Config {
        model: "test-model".into(),
        ..Config::default()
    };
    let settings = AgentSettings::from_config(&config, ws.path());
    let mut agent = Agent::new(
        std::sync::Arc::new(DummyProvider),
        ToolRegistry::builtin(false),
        settings,
        ToolContext::new(ws.path(), false),
    );
    agent.set_messages(vec![
        Message::user("first turn"),
        Message::assistant(vec![ContentBlock::text("first reply")]),
        Message::user("second turn"),
        Message::assistant(vec![ContentBlock::text("second reply")]),
    ]);
    let mut session = Session::create_in(&sessions_dir, ws.path(), &config.model).unwrap();
    let mut persisted = 4usize;
    let mut ui = RecordingUi::default();

    assert!(
        command(
            "/conventions",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(
        ui.notices.iter().any(|n| n.contains("AGENTS.md")),
        "{:?}",
        ui.notices
    );

    std::fs::write(ws.path().join("CLAUDE.md"), "prefer small functions").unwrap();
    assert!(
        command(
            "/conventions reload",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(
        ui.notices.last().unwrap().contains("CLAUDE.md"),
        "{:?}",
        ui.notices
    );
    assert!(agent.system_prompt().contains("prefer small functions"));

    assert!(
        command(
            "/context",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(
        ui.notices.iter().any(|n| n.contains("window:")),
        "{:?}",
        ui.notices
    );

    assert!(
        command(
            "/compact",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert!(
        ui.notices.last().unwrap().contains("compacted"),
        "{:?}",
        ui.notices
    );
    assert_eq!(persisted, agent.messages().len());
    let reloaded = session.messages().unwrap();
    assert_eq!(reloaded.len(), agent.messages().len());
}

#[test]
fn model_picker_offers_mimo_and_deepseek_models() {
    let ws = temp_workspace("picker-models");
    let config = Config {
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
        ..Config::default()
    };
    let agent = Agent::new(
        std::sync::Arc::new(DummyProvider),
        ToolRegistry::builtin(false),
        AgentSettings::from_config(&config, ws.path()),
        ToolContext::new(ws.path(), false),
    );
    let repl_config = super::commands::ReplConfig::new(&config);
    let models = repl_config.models(&agent);
    assert!(
        models.contains(&"mimo mimo-v2.6-pro".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"mimo mimo-v2.6-flash".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"deepseek deepseek-flash".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"minimax MiniMax-M4".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"minimax MiniMax-M3.1-Flash".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"minimax MiniMax-M2.7".to_string()),
        "{models:?}"
    );
}

#[test]
fn model_switch_refreshes_inferred_context_window_only_when_unpinned() {
    let ws = temp_workspace("interactive-model-window");
    let sessions_dir = ws.path().join("sessions");

    let unpinned = Config {
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
        context_window: None,
        ..Config::default()
    };
    let mut agent = Agent::new(
        std::sync::Arc::new(DummyProvider),
        ToolRegistry::builtin(false),
        AgentSettings::from_config(&unpinned, ws.path()),
        ToolContext::new(ws.path(), false),
    );
    let mut session = Session::create_in(&sessions_dir, ws.path(), &unpinned.model).unwrap();
    let mut persisted = 0usize;
    let mut ui = RecordingUi::default();

    assert_eq!(agent.context_stats().context_window, 128_000);
    command(
        "/model gpt-4.1",
        &mut agent,
        &mut session,
        &mut ui,
        &unpinned,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(agent.context_stats().context_window, 1_000_000);
    command(
        "/model gpt-4o-mini",
        &mut agent,
        &mut session,
        &mut ui,
        &unpinned,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(agent.context_stats().context_window, 128_000);

    let pinned = Config {
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
        context_window: Some(32_768),
        ..Config::default()
    };
    let mut pinned_agent = Agent::new(
        std::sync::Arc::new(DummyProvider),
        ToolRegistry::builtin(false),
        AgentSettings::from_config(&pinned, ws.path()),
        ToolContext::new(ws.path(), false),
    );
    command(
        "/model gpt-4.1",
        &mut pinned_agent,
        &mut session,
        &mut ui,
        &pinned,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(pinned_agent.context_stats().context_window, 32_768);
}

#[test]
fn approval_undo_sessions_and_resume_commands_work() {
    let ws = temp_workspace("interactive-m2");
    let sessions_dir = ws.path().join("sessions");

    let config = Config {
        model: "test-model".into(),
        ..Config::default()
    };
    let mut agent = Agent::new(
        std::sync::Arc::new(DummyProvider),
        ToolRegistry::builtin(true),
        AgentSettings::from_config(&config, ws.path()),
        ToolContext::new(ws.path(), true),
    );

    let older = Session::create_in(&sessions_dir, ws.path(), "test-model").unwrap();
    older.append(&Message::user("older prompt")).unwrap();
    let older_id = older.id.clone();

    let mut session = Session::create_in(&sessions_dir, ws.path(), "test-model").unwrap();
    session.append(&Message::user("newer prompt")).unwrap();
    let mut persisted = 1usize;
    let mut ui = RecordingUi::default();

    command(
        "/approval read-only",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(agent.approval_mode(), ApprovalMode::ReadOnly);
    assert!(!agent.tool_names().contains(&"write"));

    command(
        "/undo",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert!(ui.notices.last().unwrap().contains("nothing to undo"));

    command(
        "/sessions",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert!(
        ui.notices.iter().any(|n| n.contains("older prompt")),
        "{:?}",
        ui.notices
    );

    command(
        &format!("/resume {older_id}"),
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(session.id, older_id);
    assert_eq!(persisted, 1);
    assert_eq!(agent.messages()[0].text(), "older prompt");
}

#[test]
fn undo_command_supports_count_force_drop_and_clears_always_allowed_on_session_change() {
    use crate::approval::{ApprovalDecision, ApprovalRequest};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    assert_eq!(parse_undo_args(""), Ok((1, false, false)));
    assert_eq!(parse_undo_args("3"), Ok((3, false, false)));
    assert_eq!(parse_undo_args("2 --force"), Ok((2, true, false)));
    assert_eq!(parse_undo_args("-f 2"), Ok((2, true, false)));
    assert_eq!(parse_undo_args("drop"), Ok((0, false, true)));
    assert!(parse_undo_args("0").is_err());
    assert!(parse_undo_args("nope").is_err());

    struct StepProvider(Mutex<VecDeque<Vec<ContentBlock>>>);
    impl Provider for StepProvider {
        fn name(&self) -> &str {
            "step"
        }
        fn stream(
            &self,
            _request: &ChatRequest<'_>,
            _sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<StreamOutcome> {
            let blocks = self.0.lock().unwrap().pop_front().unwrap();
            Ok(StreamOutcome {
                blocks,
                stop_reason: "stop".into(),
                usage: Usage::default(),
            })
        }
    }
    #[derive(Default)]
    struct AllowSessionUi {
        notices: Vec<String>,
    }
    impl Ui for AllowSessionUi {
        fn on_notice(&mut self, message: &str) {
            self.notices.push(message.to_string());
        }
        fn confirm_tool(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
            ApprovalDecision::AllowToolForSession
        }
    }

    let ws = temp_workspace("interactive-undo-count");
    let sessions_dir = ws.path().join("sessions");
    let config = Config {
        model: "test-model".into(),
        approval: ApprovalMode::Ask,
        ..Config::default()
    };
    let provider = std::sync::Arc::new(StepProvider(Mutex::new(VecDeque::from([
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "f1.txt", "content": "one\n"}),
        }],
        vec![ContentBlock::ToolUse {
            id: "c2".into(),
            name: "write".into(),
            input: json!({"path": "f2.txt", "content": "two\n"}),
        }],
        vec![ContentBlock::text("done")],
    ]))));
    let mut agent = Agent::new(
        provider,
        ToolRegistry::builtin(false),
        AgentSettings::from_config(&config, ws.path()),
        ToolContext::new(ws.path(), false),
    );
    let mut ui = AllowSessionUi::default();
    agent.run_turn("write two files", &mut ui).unwrap();
    assert_eq!(agent.undo_count(), 2);
    assert_eq!(agent.always_allowed_tools(), vec!["write"]);

    let other = Session::create_in(&sessions_dir, ws.path(), "test-model").unwrap();
    let other_id = other.id.clone();
    let mut session = Session::create_in(&sessions_dir, ws.path(), "test-model").unwrap();
    let mut persisted = 0usize;

    command(
        "/undo nope",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert!(ui.notices.last().unwrap().contains("usage: /undo"));

    // External edit blocks `/undo 2`, then `/undo drop` skips f2 and `/undo` reverts f1.
    std::fs::write(ws.path().join("f2.txt"), "external\n").unwrap();
    command(
        "/undo 2",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert!(ui.notices.last().unwrap().contains("modified externally"));
    assert_eq!(agent.undo_count(), 2);

    command(
        "/undo drop",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(agent.undo_count(), 1);
    assert!(ws.path().join("f2.txt").exists());

    // Force-undo f1 after an external edit.
    std::fs::write(ws.path().join("f1.txt"), "external1\n").unwrap();
    command(
        "/undo --force",
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert_eq!(agent.undo_count(), 0);
    assert!(!ws.path().join("f1.txt").exists());

    command(
        &format!("/resume {other_id}"),
        &mut agent,
        &mut session,
        &mut ui,
        &config,
        &mut persisted,
    )
    .unwrap();
    assert!(agent.always_allowed_tools().is_empty());
}
