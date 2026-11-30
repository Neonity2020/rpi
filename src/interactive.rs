//! Interactive terminal session.
//!
//! The REPL owns nothing but orchestration: it reads a line, either handles a
//! slash command or hands the text to the agent, then persists the new
//! transcript entries. Ctrl+C cancels the prompt, Ctrl+D exits.

use std::path::PathBuf;

use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

use crate::agent::Agent;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::session::Session;
use crate::ui::{StreamUi, Ui, format_duration};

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

    loop {
        match editor.readline("rpi> ") {
            Ok(line) => {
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
                println!();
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
    println!(
        "{}",
        style.dim(&format!(
            "cwd {}   tools {}{}",
            session.cwd.display(),
            agent.tool_names().join(", "),
            if config.allow_shell {
                ""
            } else {
                "   (shell disabled)"
            }
        ))
    );
    println!(
        "{}",
        style.dim(&format!("session {}", session.path.display()))
    );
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
    let snapshot = agent.messages().len();
    match agent.run_turn(text, ui) {
        Ok(report) => {
            if let Err(e) = session.append_all(&agent.messages()[*persisted..]) {
                ui.on_notice(&format!("warning: session not saved: {e}"));
            }
            *persisted = agent.messages().len();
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
        Err(e) => {
            // Roll back so the next request never contains a dangling tool_use.
            agent.truncate_messages(snapshot);
            ui.on_notice(&format!("error: {e}"));
        }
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
    ui: &mut StreamUi,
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
            *session = Session::create(&cwd, agent.model())?;
            *persisted = 0;
            ui.on_notice("conversation cleared; started a new session file");
        }
        "/model" => {
            if arg.is_empty() {
                ui.on_notice(&format!("model: {}", agent.model()));
            } else {
                agent.set_model(arg);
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
            ui.on_notice(&format!(
                "tokens: {} in / {} out ({} total)",
                usage.input_tokens,
                usage.output_tokens,
                usage.total()
            ));
            ui.on_notice(&format!(
                "context: ~{} tokens in {} messages",
                agent.estimated_tokens(),
                agent.messages().len()
            ));
        }
        "/system" => {
            ui.on_notice(agent.system_prompt());
        }
        "/config" => {
            ui.on_notice(&config.summary());
            ui.on_notice(&format!(
                "config file: {:?}",
                crate::config::config_file_path()
            ));
        }
        other => {
            ui.on_notice(&format!("unknown command '{other}' — try /help"));
        }
    }
    Ok(true)
}

const HELP: &str = "\
commands:
  /help              show this help
  /model [name]      show or switch the model for this session
  /tools             list available tools
  /session           show the session file and message count
  /usage             token usage and transcript size
  /system            print the system prompt
  /config            show effective configuration
  /clear             start a fresh conversation and session file
  /exit, /quit       leave rpi

prompting:
  Enter sends one message. Ctrl+C clears the current line, Ctrl+D exits.
  Single-line editor with history (~/.rpi/history.txt); use ↑/↓ to recall.
";
