//! Interactive terminal session.
//!
//! The REPL owns nothing but orchestration: it reads a line, either handles a
//! slash command or hands the text to the agent, then persists the new
//! transcript entries. Ctrl+C cancels the prompt, Ctrl+D exits.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

use crate::agent::Agent;
use crate::approval::ApprovalMode;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::session::Session;
use crate::ui::{StreamUi, Ui, format_duration};

/// Two Ctrl+C presses within this window at the prompt exit the REPL.
const QUIT_INTERRUPT_WINDOW: Duration = Duration::from_secs(2);

/// Path of the persistent input history file.
fn history_path() -> Option<PathBuf> {
    crate::config::home_dir().map(|home| home.join(".rpi").join("history.txt"))
}

/// Run the interactive loop until the user exits.
///
/// `persisted` is the number of transcript messages already written to
/// `session`; it is updated as new messages are appended.
pub fn run(
    agent: &mut Agent,
    session: &mut Session,
    ui: &mut StreamUi,
    config: &Config,
    persisted: &mut usize,
) -> Result<()> {
    let history = history_path();
    if let Some(path) = &history {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let mut editor = DefaultEditor::new()
        .map_err(|e| Error::Config(format!("cannot initialize line editor: {e}")))?;
    if let Some(path) = &history {
        let _ = editor.load_history(path);
    }

    banner(agent, session, ui, config, *persisted);
    let mut last_interrupt: Option<Instant> = None;

    loop {
        match editor.readline("rpi> ") {
            Ok(line) => {
                last_interrupt = None;
                let text = line.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                let _ = editor.add_history_entry(text.as_str());
                if text.starts_with('/') {
                    if !command(&text, agent, session, ui, config, persisted)? {
                        break;
                    }
                    continue;
                }
                run_prompt(&text, agent, session, ui, persisted);
            }
            Err(ReadlineError::Interrupted) => {
                // First Ctrl+C clears the line; a quick second one quits, the
                // same convention as a shell or the Python REPL.
                let now = Instant::now();
                let quitting = last_interrupt
                    .is_some_and(|previous| now.duration_since(previous) < QUIT_INTERRUPT_WINDOW);
                last_interrupt = Some(now);
                if quitting {
                    println!();
                    break;
                }
                println!();
                ui.on_notice("Ctrl+C again within 2s to exit (Ctrl+D quits immediately)");
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(e) => {
                return Err(Error::Config(format!("input error: {e}")));
            }
        }
    }

    if let Some(path) = &history {
        let _ = editor.save_history(path);
    }
    Ok(())
}

fn banner(agent: &Agent, session: &Session, ui: &mut StreamUi, config: &Config, persisted: usize) {
    let style = ui.style();
    let title = format!(
        "rpi {} — {} via {}",
        env!("CARGO_PKG_VERSION"),
        agent.model(),
        agent.provider_name()
    );
    println!("{}", style.bold(&title));
    let mode_note = if agent.approval_mode() == ApprovalMode::Auto {
        String::new()
    } else {
        format!("   mode {}", agent.approval_mode())
    };
    println!(
        "{}",
        style.dim(&format!(
            "cwd {}   tools {}{}{}",
            session.cwd.display(),
            agent.tool_names().join(", "),
            if config.allow_shell {
                ""
            } else {
                "   (shell disabled)"
            },
            mode_note
        ))
    );
    println!(
        "{}",
        style.dim(&format!("session {}", session.path.display()))
    );
    if !agent.conventions().is_empty() {
        let items: Vec<String> = agent
            .conventions()
            .iter()
            .map(|file| format!("{} ({})", file.label, format_bytes(file.bytes)))
            .collect();
        println!(
            "{}",
            style.dim(&format!("conventions {}", items.join(", ")))
        );
    }
    if persisted > 0 {
        ui.on_notice(&format!(
            "resumed {persisted} messages from the previous session"
        ));
    }
    ui.on_notice("type /help for commands, Ctrl+D to exit");
    println!();
}

/// Handle one prompt: run the turn, then persist whatever it produced.
fn run_prompt(
    text: &str,
    agent: &mut Agent,
    session: &mut Session,
    ui: &mut StreamUi,
    persisted: &mut usize,
) {
    match agent.run_turn(text, ui) {
        Ok(report) => {
            if report.compacted {
                match session.append_compaction(agent.messages()) {
                    Ok(()) => *persisted = agent.messages().len(),
                    Err(e) => ui.on_notice(&format!("warning: session not saved: {e}")),
                }
            } else {
                for message in &agent.messages()[*persisted..] {
                    if let Err(e) = session.append(message) {
                        ui.on_notice(&format!("warning: session not saved: {e}"));
                        break;
                    }
                    *persisted += 1;
                }
            }
            ui.on_notice(&format!(
                "· {} step{}, {} tool call{}, {} tokens, {}",
                report.steps,
                plural(report.steps),
                report.tool_calls,
                plural(report.tool_calls),
                report.usage.total(),
                format_duration(report.elapsed)
            ));
        }
        // The agent already rolled the transcript back for this turn.
        Err(Error::Cancelled) => ui.on_notice("interrupted; turn rolled back"),
        Err(e) => ui.on_notice(&format!("error: {e}")),
    }
}

fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Handle a slash command. Returns `false` when the session should end.
fn command(
    text: &str,
    agent: &mut Agent,
    session: &mut Session,
    ui: &mut dyn Ui,
    config: &Config,
    persisted: &mut usize,
) -> Result<bool> {
    let mut parts = text.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or_default();
    let arg = parts.next().unwrap_or_default().trim();

    match name {
        "/help" | "/?" => {
            ui.on_notice(HELP);
        }
        "/exit" | "/quit" | "/q" => return Ok(false),
        "/clear" => {
            let cwd = session.cwd.clone();
            agent.clear();
            agent.clear_undo();
            *session = match session.path.parent() {
                Some(dir) => Session::create_in(dir, &cwd, agent.model())?,
                None => Session::create(&cwd, agent.model())?,
            };
            *persisted = 0;
            ui.on_notice("conversation cleared; started a new session file");
        }
        "/model" => {
            if arg.is_empty() {
                ui.on_notice(&format!("model: {}", agent.model()));
            } else {
                agent.set_model(arg);
                if config.context_window.is_none() {
                    agent.set_context_window(crate::context::default_context_window(
                        &config.provider,
                        agent.model(),
                    ));
                }
                ui.on_notice(&format!("model switched to {}", agent.model()));
            }
        }
        "/tools" => {
            ui.on_notice(&format!("tools: {}", agent.tool_names().join(", ")));
        }
        "/session" => {
            ui.on_notice(&format!("file: {}", session.path.display()));
            ui.on_notice(&format!("messages: {}", agent.messages().len()));
        }
        "/usage" | "/tokens" => {
            let usage = agent.usage();
            let stats = agent.context_stats();
            ui.on_notice(&format!(
                "tokens: {} in / {} out ({} total)",
                usage.input_tokens,
                usage.output_tokens,
                usage.total()
            ));
            ui.on_notice(&format!(
                "context: ~{} / {} tokens ({:.1}%) in {} messages",
                stats.effective_tokens(),
                stats.context_window,
                stats.utilization_pct(),
                stats.message_count
            ));
        }
        "/context" => {
            let stats = agent.context_stats();
            let threshold =
                crate::context::auto_compact_threshold(stats.context_window, config.max_tokens);
            ui.on_notice(&format!(
                "window: {} tokens (auto-compact {} at ~{})",
                stats.context_window,
                if stats.auto_compact { "on" } else { "off" },
                threshold
            ));
            ui.on_notice(&format!(
                "budget: ~{} used ({:.1}%) — system/conventions ~{}, tools ~{}, messages ~{} ({} msgs)",
                stats.effective_tokens(),
                stats.utilization_pct(),
                stats.system_tokens,
                stats.tools_tokens,
                stats.messages_tokens,
                stats.message_count
            ));
            if let Some(reported) = stats.last_reported_input_tokens {
                ui.on_notice(&format!("last provider input: {reported} tokens"));
            }
            if agent.conventions().is_empty() {
                ui.on_notice("conventions: none loaded");
            } else {
                let items: Vec<String> = agent
                    .conventions()
                    .iter()
                    .map(|file| {
                        let note = if file.truncated { " [truncated]" } else { "" };
                        format!("{} ({}){note}", file.label, format_bytes(file.bytes))
                    })
                    .collect();
                ui.on_notice(&format!(
                    "conventions: {} file(s) — {}",
                    agent.conventions().len(),
                    items.join(", ")
                ));
            }
        }
        "/compact" => {
            let focus = (!arg.is_empty()).then_some(arg);
            match agent.compact(focus, ui) {
                Ok(Some(report)) => {
                    match session.append_compaction(agent.messages()) {
                        Ok(()) => *persisted = agent.messages().len(),
                        Err(e) => ui.on_notice(&format!("warning: session not saved: {e}")),
                    }
                    let kind = if report.used_llm_summary {
                        "summarized"
                    } else if report.pruned_tool_results > 0 {
                        "pruned old tool outputs"
                    } else {
                        "deterministic fallback"
                    };
                    ui.on_notice(&format!(
                        "compacted ({kind}): {} -> {} messages (~{} -> ~{} tokens)",
                        report.before_messages,
                        report.after_messages,
                        report.before_tokens,
                        report.after_tokens
                    ));
                }
                Ok(None) => {
                    ui.on_notice("nothing to compact yet (conversation is already short)");
                }
                Err(Error::Cancelled) => ui.on_notice("compaction interrupted"),
                Err(e) => ui.on_notice(&format!("compaction failed: {e}")),
            }
        }
        "/conventions" => {
            if arg == "reload" {
                let files = agent.reload_conventions(config, &session.cwd);
                if files.is_empty() {
                    ui.on_notice("conventions reloaded: none found");
                } else {
                    let labels: Vec<String> = files
                        .iter()
                        .map(|f| format!("{} ({})", f.label, format_bytes(f.bytes)))
                        .collect();
                    ui.on_notice(&format!("conventions reloaded: {}", labels.join(", ")));
                }
            } else if agent.conventions().is_empty() {
                ui.on_notice("no project conventions loaded");
            } else {
                for file in agent.conventions() {
                    let note = if file.truncated { " [truncated]" } else { "" };
                    ui.on_notice(&format!(
                        "  {} ({}){note}",
                        file.label,
                        format_bytes(file.bytes)
                    ));
                }
            }
        }
        "/system" => {
            ui.on_notice(agent.system_prompt());
        }
        "/config" => {
            let mut effective = config.clone();
            effective.model = agent.model().to_string();
            effective.approval = agent.approval_mode();
            ui.on_notice(&effective.summary());
            ui.on_notice(&format!(
                "config file: {:?}",
                crate::config::config_file_path()
            ));
        }
        "/approval" | "/mode" => {
            if arg.is_empty() {
                let always = agent.always_allowed_tools();
                if always.is_empty() {
                    ui.on_notice(&format!("approval: {}", agent.approval_mode()));
                } else {
                    ui.on_notice(&format!(
                        "approval: {} (session always: {})",
                        agent.approval_mode(),
                        always.join(", ")
                    ));
                }
            } else {
                match ApprovalMode::parse(arg) {
                    Ok(mode) => {
                        agent.set_approval_mode(mode);
                        ui.on_notice(&format!("approval mode set to {mode}"));
                    }
                    Err(e) => ui.on_notice(&format!("{e}")),
                }
            }
        }
        "/undo" => match parse_undo_args(arg) {
            Ok((_, _, true)) => match agent.drop_last_undo() {
                Ok(msg) => ui.on_notice(&msg),
                Err(e) => ui.on_notice(&format!("{e}")),
            },
            Ok((count, force, false)) => {
                for _ in 0..count {
                    match agent.undo_last_edit_with(force) {
                        Ok(msg) => ui.on_notice(&msg),
                        Err(e) => {
                            ui.on_notice(&format!("{e}"));
                            break;
                        }
                    }
                }
            }
            Err(usage) => ui.on_notice(usage),
        },
        "/sessions" => {
            let listed = match session.path.parent() {
                Some(dir) => Session::list_recent_in(dir, Some(15))?,
                None => Session::list_recent(&session.cwd, 15)?,
            };
            if listed.is_empty() {
                ui.on_notice("no saved sessions for this directory");
            } else {
                for item in listed {
                    let marker = if item.id == session.id { "*" } else { " " };
                    let model = if item.model.is_empty() {
                        "-"
                    } else {
                        item.model.as_str()
                    };
                    ui.on_notice(&format!(
                        "{marker} {}  ({} msgs, {model})  {}",
                        item.id, item.message_count, item.preview
                    ));
                }
            }
        }
        "/resume" => {
            if arg.is_empty() {
                ui.on_notice("usage: /resume <session-id-or-prefix> (see /sessions)");
            } else {
                let loaded = match session.path.parent() {
                    Some(dir) => Session::load_by_id_in(dir, &session.cwd, arg),
                    None => Session::load_by_id(&session.cwd, arg),
                };
                match loaded {
                    Ok(Some((new_session, messages))) => {
                        *persisted = messages.len();
                        agent.set_messages(messages);
                        agent.clear_undo();
                        agent.clear_always_allowed();
                        *session = new_session;
                        ui.on_notice(&format!(
                            "resumed session {} ({} messages)",
                            session.id, *persisted
                        ));
                    }
                    Ok(None) => ui.on_notice(&format!("session '{arg}' not found")),
                    Err(e) => ui.on_notice(&format!("{e}")),
                }
            }
        }
        other => {
            ui.on_notice(&format!("unknown command '{other}' — try /help"));
        }
    }
    Ok(true)
}

fn parse_undo_args(arg: &str) -> std::result::Result<(usize, bool, bool), &'static str> {
    let tokens: Vec<&str> = arg.split_whitespace().collect();
    if tokens.is_empty() {
        return Ok((1, false, false));
    }
    if tokens.len() == 1 && tokens[0] == "drop" {
        return Ok((0, false, true));
    }
    let mut count: Option<usize> = None;
    let mut force = false;
    for token in tokens {
        match token {
            "--force" | "-f" if !force => force = true,
            _ if count.is_none() => {
                let parsed = token
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or("usage: /undo [n] [--force] | /undo drop")?;
                count = Some(parsed);
            }
            _ => return Err("usage: /undo [n] [--force] | /undo drop"),
        }
    }
    Ok((count.unwrap_or(1), force, false))
}

const HELP: &str = "\
commands:
  /help              show this help
  /model [name]      show or switch the model for this session
  /approval [mode]   show or switch approval mode (auto | ask | read-only)
  /undo [n] [flags]  revert recent file edits (`--force`, or `/undo drop`)
  /tools             list available tools
  /session           show the session file and message count
  /sessions          list recent sessions for this directory
  /resume <id>       switch to another saved session (exact id or prefix)
  /usage             token usage and context utilization
  /context           detailed context window breakdown
  /compact [focus]   summarize earlier turns to free context space
  /conventions       list loaded project conventions (`/conventions reload` to refresh)
  /system            print the system prompt
  /config            show effective configuration
  /clear             start a fresh conversation and session file
  /exit, /quit       leave rpi

prompting:
  Enter sends one message.
  Ctrl+C while the model is answering interrupts that turn and keeps rpi alive.
  Ctrl+C at the prompt clears the line; press it twice within 2s to exit.
  Ctrl+D exits immediately.
  Single-line editor with history (~/.rpi/history.txt); use ↑/↓ to recall.
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentSettings;
    use crate::model::{ContentBlock, Message, Usage};
    use crate::provider::{ChatRequest, Provider, StreamEvent, StreamOutcome};
    use crate::tools::test_support::temp_workspace;
    use crate::tools::{ToolContext, ToolRegistry};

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
}
