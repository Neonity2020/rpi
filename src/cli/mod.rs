//! CLI dispatch, terminal presentation, and interactive REPL.

pub mod args;
mod conversation;
pub mod repl;
mod tui;
pub mod ui;

use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::agent::{Agent, AgentSettings};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::provider::{self, Provider};
use crate::session::Session;
use crate::tools::{ToolContext, ToolRegistry};
use crate::ui::{PlainUi, StreamUi, Style, Ui};

use args::{HELP, parse_args, resolve_approval_override, validate_cli_conflicts};

/// Run the `rpi` CLI with the current process arguments.
pub fn run() -> Result<()> {
    let cli = parse_args(std::env::args().skip(1))?;
    if cli.help {
        print!("{HELP}");
        return Ok(());
    }
    if cli.version {
        println!("rpi {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    // `.env` is loaded before configuration so RPI_* keys work from the file.
    let env_file = config::load_dotenv(cli.env_file.as_deref().map(std::path::Path::new))?;
    if cli.env_file.is_some()
        && let Some(path) = &env_file
    {
        eprintln!("rpi: loaded env from {}", path.display());
    }

    validate_cli_conflicts(&cli)?;
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if cli.tui && !terminal {
        return Err(Error::Config(
            "--tui requires an interactive terminal on stdin and stdout".into(),
        ));
    }

    let prompt = cli.prompt.join(" ");
    let interactive_mode = prompt.trim().is_empty() && !cli.print && cli.output_format.is_none();
    if !interactive_mode && prompt.trim().is_empty() {
        return Err(Error::Config(
            "no prompt provided; pass text after -p or run rpi without arguments for interactive mode"
                .to_string(),
        ));
    }

    let cwd = std::env::current_dir()?;
    let mut config = Config::load_with_cli(cli.provider.as_deref(), cli.model.as_deref())?;
    if cli.no_conventions {
        config.load_conventions = false;
    }
    config.approval = resolve_approval_override(&cli, config.approval)?;
    config.validate()?;
    if cli.mode.as_deref() == Some("rpc") {
        return crate::runtime::rpc::run(config, &cwd);
    }

    if config.api_key.is_none() {
        let env_hint = match config.provider.as_str() {
            config::PROVIDER_ANTHROPIC => "RPI_API_KEY or ANTHROPIC_API_KEY",
            config::PROVIDER_MIMO => "RPI_API_KEY, XIAOMI_TOKEN_PLAN_CN_API_KEY, or MIMO_API_KEY",
            config::PROVIDER_DEEPSEEK => "RPI_API_KEY or DEEPSEEK_API_KEY",
            config::PROVIDER_MINIMAX => "RPI_API_KEY, MINIMAX_CN_API_KEY, or MINIMAX_API_KEY",
            _ => "RPI_API_KEY or OPENAI_API_KEY",
        };
        eprintln!(
            "rpi: no API key configured; sending unauthenticated requests to {} \
             (fine for local servers, otherwise set {env_hint})",
            config.effective_base_url()
        );
    }

    let provider: Arc<dyn Provider> = provider::build(&config)?.into();
    let tools = ToolRegistry::builtin(config.allow_shell);
    let settings = AgentSettings::from_config(&config, &cwd);
    let context = ToolContext::new(&cwd, config.allow_shell);
    let mut agent = Agent::new(provider, tools, settings, context);

    // Ctrl+C must interrupt the in-flight request instead of killing rpi. The
    // handler only flips an atomic flag; the agent loop polls it every 25ms.
    // The interactive frontends handle Ctrl+C key presses at the prompt.
    let cancel = agent.cancel_handle();
    if let Err(error) = ctrlc::set_handler(move || cancel.store(true, Ordering::SeqCst)) {
        eprintln!("rpi: warning: cannot install Ctrl+C handler: {error}");
    }

    let loaded = if let Some(id) = cli.session.as_deref() {
        Some(Session::load_by_id(&cwd, id)?.ok_or_else(|| {
            Error::Session(format!(
                "session '{id}' not found (run /sessions in interactive mode to list)"
            ))
        })?)
    } else if cli.resume {
        Session::load_latest(&cwd)?
    } else {
        None
    };
    let existing_session = loaded.map(|(session, messages)| {
        agent.set_messages(messages);
        session
    });
    let style = Style::detect(cli.no_color);
    if interactive_mode {
        let persisted = agent.messages().len();
        let mut conversation = conversation::Conversation::new(cwd, existing_session, persisted)?;
        if terminal && !cli.repl {
            return tui::run(agent, conversation, config, style.color);
        }
        return repl::run_interactive(
            &mut agent,
            &mut conversation,
            &mut StreamUi::new(style),
            &config,
        );
    }

    if cli.output_format.as_deref() == Some("json") {
        struct SilentUi;
        impl Ui for SilentUi {}
        let mut silent_ui = SilentUi;
        let snapshot = agent.messages().len();
        let report = agent.run_turn(&prompt, &mut silent_ui)?;
        let session = match existing_session {
            Some(session) => session,
            None => Session::create(&cwd, &config.model)?,
        };
        if report.compacted {
            session.append_compaction(agent.messages())?;
        } else {
            session.append_all(&agent.messages()[snapshot..])?;
        }
        let payload = serde_json::json!({
            "session_id": session.id,
            "provider": config.provider,
            "model": config.model,
            "text": report.text,
            "steps": report.steps,
            "tool_calls": report.tool_calls,
            "usage": report.usage,
            "elapsed_ms": report.elapsed.as_millis(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let mut plain_ui = PlainUi::new(style);
    let snapshot = agent.messages().len();
    let report = agent.run_turn(&prompt, &mut plain_ui)?;
    let session = match existing_session {
        Some(session) => session,
        None => Session::create(&cwd, &config.model)?,
    };
    if report.compacted {
        session.append_compaction(agent.messages())?;
    } else {
        session.append_all(&agent.messages()[snapshot..])?;
    }
    if report.text.trim().is_empty() {
        plain_ui.on_notice("(model returned no text)");
    }
    plain_ui.on_notice(&format!(
        "· {} step{} · {} tokens · {}",
        report.steps,
        if report.steps == 1 { "" } else { "s" },
        report.usage.total(),
        ui::format_duration(report.elapsed)
    ));
    Ok(())
}
