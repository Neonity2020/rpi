//! Slash command handling and session-local model switching for the REPL.

use crate::agent::Agent;
use crate::approval::ApprovalMode;
use crate::cli::conversation::Conversation;
use crate::config::{
    Config, PROVIDER_DEEPSEEK, PROVIDER_MIMO, PROVIDER_MINIMAX, PROVIDER_OPENAI, suggested_models,
};
use crate::error::{Error, Result};
use crate::provider;
use crate::ui::{MODEL_USAGE, Ui};

pub(in crate::cli) struct ReplConfig<'a> {
    startup: &'a Config,
    pub(super) active: Config,
    recent_models: Vec<String>,
}

impl<'a> ReplConfig<'a> {
    pub(in crate::cli) fn new(startup: &'a Config) -> Self {
        Self {
            startup,
            active: startup.clone(),
            recent_models: Vec::new(),
        }
    }

    pub(super) fn switch_model(&mut self, arg: &str, agent: &mut Agent) -> Result<()> {
        let (provider_name, model) = arg
            .split_once(char::is_whitespace)
            .unwrap_or((&self.active.provider, arg));
        let model = model.trim();
        if model.is_empty() || model.starts_with("--") || model.contains(char::is_whitespace) {
            return Err(Error::Config(MODEL_USAGE.to_string()));
        }

        let provider_name = provider_name.to_ascii_lowercase();
        let provider_changed = provider_name != self.active.provider;
        let mut next = if !provider_changed {
            self.active.clone()
        } else if provider_name == self.startup.provider {
            self.startup.clone()
        } else {
            Config {
                provider: provider_name,
                base_url: None,
                api_key: None,
                ..self.startup.clone()
            }
        };
        next.model = model.to_string();
        next.validate()?;

        if provider_changed {
            next.apply_provider_key_fallback_with(|key| std::env::var(key).ok());
            agent.set_provider(provider::build(&next)?.into());
        }
        agent.set_context_window(next.effective_context_window());
        agent.set_model(next.model.clone());
        self.active = next;
        let selected = format!("{} {}", self.active.provider, self.active.model);
        self.recent_models.retain(|model| model != &selected);
        self.recent_models.insert(0, selected);
        self.recent_models.truncate(5);
        Ok(())
    }

    pub(super) fn models(&self, agent: &Agent) -> Vec<String> {
        let mut models = vec![format!("{} {}", self.active.provider, agent.model())];
        let startup = format!("{} {}", self.startup.provider, self.startup.model);
        for model in self.recent_models.iter().cloned().chain([startup]).chain(
            [
                PROVIDER_OPENAI,
                PROVIDER_MIMO,
                PROVIDER_DEEPSEEK,
                PROVIDER_MINIMAX,
            ]
            .into_iter()
            .flat_map(|provider| {
                suggested_models(provider)
                    .iter()
                    .map(move |model| format!("{provider} {model}"))
            }),
        ) {
            if !models.contains(&model) {
                models.push(model);
            }
        }
        models
    }
}

/// Handle a slash command. Returns `false` when the session should end.
pub(in crate::cli) fn command(
    text: &str,
    agent: &mut Agent,
    conversation: &mut Conversation,
    ui: &mut dyn Ui,
    config: &mut ReplConfig<'_>,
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
            agent.clear();
            agent.clear_undo();
            conversation.clear();
            ui.on_notice("conversation cleared");
        }
        "/model" => {
            let selected = if arg.is_empty() {
                ui.pick_model(&config.models(agent))
            } else {
                Some(arg.to_owned())
            };
            if let Some(model) = selected {
                match config.switch_model(&model, agent) {
                    Ok(()) => ui.on_notice(&format!(
                        "model switched to {} via {}",
                        agent.model(),
                        config.active.provider
                    )),
                    Err(error) => ui.on_notice(&error.to_string()),
                }
            }
        }
        "/tools" => {
            ui.on_notice(&format!("tools: {}", agent.tool_names().join(", ")));
        }
        "/session" => {
            if let Some(session) = &conversation.saved {
                ui.on_notice(&format!("file: {}", session.path.display()));
            } else {
                ui.on_notice("session will be saved after the first completed turn");
            }
            ui.on_notice(&format!("messages: {}", agent.messages().len()));
        }
        "/usage" | "/tokens" => {
            let usage = agent.usage();
            let stats = agent.context_stats();
            let cache_note = if usage.cache_read_tokens > 0 || usage.cache_creation_tokens > 0 {
                format!(
                    " — cache: {} read / {} write",
                    usage.cache_read_tokens, usage.cache_creation_tokens
                )
            } else {
                String::new()
            };
            ui.on_notice(&format!(
                "tokens: {} in / {} out ({} total){cache_note}",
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
            let threshold = crate::context::auto_compact_threshold(
                stats.context_window,
                config.active.max_tokens,
            );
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
                    match conversation.persist(agent, true) {
                        Ok(()) => {}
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
                let files = agent.reload_conventions(&config.active, &conversation.cwd);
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
            let mut effective = config.active.clone();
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
            let listed = conversation.recent(15)?;
            if listed.is_empty() {
                ui.on_notice("no saved sessions for this directory");
            } else {
                for item in listed {
                    let marker = if conversation
                        .saved
                        .as_ref()
                        .is_some_and(|session| session.id == item.id)
                    {
                        "*"
                    } else {
                        " "
                    };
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
                match conversation.load(arg) {
                    Ok(Some((new_session, messages))) => {
                        let count = messages.len();
                        let id = new_session.id.clone();
                        agent.set_messages(messages);
                        agent.clear_undo();
                        agent.clear_always_allowed();
                        conversation.resume(new_session, count);
                        ui.on_notice(&format!("resumed session {id} ({count} messages)"));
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

pub(super) fn parse_undo_args(arg: &str) -> std::result::Result<(usize, bool, bool), &'static str> {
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

pub(super) fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    }
}

const HELP: &str = "\
commands:
  /help              show this help
  /model             open the model picker
  /model <model>     switch models on the active provider
  /model <provider> <model>  switch provider and model (openai | anthropic | mimo | deepseek)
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
