//! Interactive terminal session.
//!
//! The REPL owns nothing but orchestration: it reads a line, either handles a
//! slash command or hands the text to the agent, then persists the new
//! transcript entries. Ctrl+C cancels the prompt, Ctrl+D exits.

pub(super) mod commands;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

use crate::agent::Agent;
use crate::approval::ApprovalMode;
use crate::cli::conversation::{Conversation, run_prompt};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::session::Session;
use crate::ui::{StreamUi, Ui};

use commands::{ReplConfig, command, format_bytes};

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
    let mut conversation =
        Conversation::new(session.cwd.clone(), Some(session.clone()), *persisted)?;
    let result = run_interactive(agent, &mut conversation, ui, config);
    *session = conversation.ensure_saved(agent.model())?.clone();
    *persisted = conversation.persisted;
    result
}

pub(super) fn run_interactive(
    agent: &mut Agent,
    conversation: &mut Conversation,
    ui: &mut StreamUi,
    config: &Config,
) -> Result<()> {
    let history = history_path();
    if let Some(path) = &history
        && let Some(parent) = path.parent()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut editor = DefaultEditor::new()
        .map_err(|e| Error::Config(format!("cannot initialize line editor: {e}")))?;
    if let Some(path) = &history {
        let _ = editor.load_history(path);
    }

    banner(agent, conversation, ui, config);
    let mut config = ReplConfig::new(config);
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
                    if !command(&text, agent, conversation, ui, &mut config)? {
                        break;
                    }
                    continue;
                }
                run_prompt(&text, agent, conversation, ui);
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

/// Execute a single slash command against an agent/session/UI without starting rustyline.
///
/// Primarily useful for scripted control and non-TTY integration tests.
pub fn dispatch_command(
    text: &str,
    agent: &mut Agent,
    session: &mut Session,
    ui: &mut dyn Ui,
    config: &Config,
    persisted: &mut usize,
) -> Result<bool> {
    let mut repl_config = ReplConfig::new(config);
    let mut conversation =
        Conversation::new(session.cwd.clone(), Some(session.clone()), *persisted)?;
    let result = command(text, agent, &mut conversation, ui, &mut repl_config)?;
    *session = conversation.ensure_saved(agent.model())?.clone();
    *persisted = conversation.persisted;
    Ok(result)
}

fn banner(agent: &Agent, conversation: &Conversation, ui: &mut StreamUi, config: &Config) {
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
            conversation.cwd.display(),
            agent.tool_names().join(", "),
            if config.allow_shell {
                ""
            } else {
                "   (shell disabled)"
            },
            mode_note
        ))
    );
    if let Some(session) = &conversation.saved {
        println!(
            "{}",
            style.dim(&format!("session {}", session.path.display()))
        );
    }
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
    if conversation.persisted > 0 {
        ui.on_notice(&format!(
            "resumed {} messages from the previous session",
            conversation.persisted
        ));
    }
    ui.on_notice("type /help for commands, Ctrl+D to exit");
    println!();
}

#[cfg(test)]
mod tests;
