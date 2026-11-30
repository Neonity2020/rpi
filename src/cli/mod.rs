//! CLI dispatch, terminal presentation, and interactive REPL.

pub mod args;
pub mod repl;
pub mod ui;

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
    if cli.env_file.is_some() {
        if let Some(path) = &env_file {
            eprintln!("rpi: loaded env from {}", path.display());
        }
    }

    let prompt = cli.prompt.join(" ");
    let interactive_mode = prompt.trim().is_empty() && !cli.print;
    if !interactive_mode && prompt.trim().is_empty() {
        return Err(Error::Config(
            "no prompt provided; pass text after -p or run rpi without arguments for interactive mode"
                .to_string(),
        ));
    }

    let cwd = std::env::current_dir()?;
    validate_cli_conflicts(&cli)?;
    let mut config = Config::load_with_cli(cli.provider.as_deref(), cli.model.as_deref())?;
    if cli.no_conventions {
        config.load_conventions = false;
    }
    config.approval = resolve_approval_override(&cli, config.approval)?;
    config.validate()?;

    if config.api_key.is_none() {
        let env_hint = match config.provider.as_str() {
            config::PROVIDER_ANTHROPIC => "RPI_API_KEY or ANTHROPIC_API_KEY",
            config::PROVIDER_MIMO => "RPI_API_KEY, XIAOMI_TOKEN_PLAN_CN_API_KEY, or MIMO_API_KEY",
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
    // At the prompt, rustyline reads Ctrl+C as a key press, so this handler is
    // not involved in the double-press quit path.
    let cancel = agent.cancel_handle();
    if let Err(error) = ctrlc::set_handler(move || cancel.store(true, Ordering::SeqCst)) {
        eprintln!("rpi: warning: cannot install Ctrl+C handler: {error}");
    }

    if interactive_mode {
        let (mut session, mut persisted) = if let Some(id) = cli.session.as_deref() {
            match Session::load_by_id(&cwd, id)? {
                Some((session, messages)) => {
                    let count = messages.len();
                    agent.set_messages(messages);
                    (session, count)
                }
                None => {
                    return Err(Error::Session(format!(
                        "session '{id}' not found (run /sessions in interactive mode to list)"
                    )));
                }
            }
        } else if cli.resume {
            match Session::load_latest(&cwd)? {
                Some((session, messages)) => {
                    let count = messages.len();
                    agent.set_messages(messages);
                    (session, count)
                }
                None => (Session::create(&cwd, &config.model)?, 0),
            }
        } else {
            (Session::create(&cwd, &config.model)?, 0)
        };
        let mut stream_ui = StreamUi::new(Style::detect(cli.no_color));
        return repl::run(
            &mut agent,
            &mut session,
            &mut stream_ui,
            &config,
            &mut persisted,
        );
    }

    // One-shot mode: answer on stdout, tool activity on stderr. Defer creating
    // a new session file until the turn succeeds so failed calls do not leave
    // empty transcripts that hijack `--resume`.
    let existing_session = if let Some(id) = cli.session.as_deref() {
        match Session::load_by_id(&cwd, id)? {
            Some((session, messages)) => {
                agent.set_messages(messages);
                Some(session)
            }
            None => {
                return Err(Error::Session(format!(
                    "session '{id}' not found (run /sessions in interactive mode to list)"
                )));
            }
        }
    } else if cli.resume {
        match Session::load_latest(&cwd)? {
            Some((session, messages)) => {
                agent.set_messages(messages);
                Some(session)
            }
            None => None,
        }
    } else {
        None
    };

    let mut plain_ui = PlainUi::new(Style::detect(cli.no_color));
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
