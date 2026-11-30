//! Black-box integration tests for REPL slash command dispatch.

mod common;

use std::sync::Arc;

use rpi::cli::repl::dispatch_command;
use rpi::{
    Agent, AgentSettings, ApprovalMode, ChatRequest, Config, ContentBlock, Provider, Result,
    Session, StreamEvent, StreamOutcome, ToolContext, ToolRegistry, Ui, Usage,
};

use common::workspace::TempWorkspace;

struct StubProvider;

impl Provider for StubProvider {
    fn name(&self) -> &str {
        "stub"
    }

    fn stream(
        &self,
        _request: &ChatRequest<'_>,
        _sink: &mut dyn FnMut(StreamEvent) -> bool,
    ) -> Result<StreamOutcome> {
        Ok(StreamOutcome {
            blocks: vec![ContentBlock::text("ok")],
            stop_reason: "stop".to_string(),
            usage: Usage::default(),
        })
    }
}

#[derive(Default)]
struct CaptureUi {
    notices: Vec<String>,
}

impl Ui for CaptureUi {
    fn on_notice(&mut self, text: &str) {
        self.notices.push(text.to_string());
    }
}

#[test]
fn repl_dispatch_switches_model_approval_and_clears_session() {
    let ws = TempWorkspace::new("repl-dispatch");
    let sessions_dir = ws.path().join(".sessions");
    let config = Config {
        provider: "openai".to_string(),
        model: "gpt-4o-mini".to_string(),
        ..Config::default()
    };
    let settings = AgentSettings::from_config(&config, ws.path());
    let mut agent = Agent::new(
        Arc::new(StubProvider),
        ToolRegistry::builtin(false),
        settings,
        ToolContext::new(ws.path(), false),
    );
    let mut session = Session::create_in(&sessions_dir, ws.path(), "gpt-4o-mini").unwrap();
    let mut ui = CaptureUi::default();
    let mut persisted = 0usize;

    assert!(
        dispatch_command(
            "/model gpt-4.1-mini",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert_eq!(agent.model(), "gpt-4.1-mini");

    assert!(
        dispatch_command(
            "/approval read-only",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert_eq!(agent.approval_mode(), ApprovalMode::ReadOnly);

    let first_id = session.id.clone();
    assert!(
        dispatch_command(
            "/clear",
            &mut agent,
            &mut session,
            &mut ui,
            &config,
            &mut persisted
        )
        .unwrap()
    );
    assert_ne!(session.id, first_id);
    assert_eq!(persisted, 0);

    assert!(
        !dispatch_command(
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
