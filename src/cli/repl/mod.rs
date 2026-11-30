//! Interactive terminal session.
//!
//! The REPL owns nothing but orchestration: it reads a line, either handles a
//! slash command or hands the text to the agent, then persists the new
//! transcript entries. Ctrl+C cancels the prompt, Ctrl+D exits.

mod commands;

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
                    if !command(&text, agent, session, ui, &mut config, persisted)? {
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
    command(text, agent, session, ui, &mut repl_config, persisted)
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

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests;
