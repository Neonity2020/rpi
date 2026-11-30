//! Command-line entry point.
//!
//! Deliberately hand-rolled parsing: the flag set is small, and keeping it
//! dependency-free means `--help` works in a baseline build and every option is
//! visible in one screen of source.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rpi::agent::AgentSettings;
use rpi::approval::ApprovalMode;
use rpi::config::{self, Config};
use rpi::error::{Error, Result};
use rpi::{
    Agent, PlainUi, Provider, Session, StreamUi, Style, ToolContext, ToolRegistry, Ui, interactive,
    provider, ui,
};

#[derive(Default, Debug)]
struct Cli {
    print: bool,
    resume: bool,
    no_color: bool,
    no_conventions: bool,
    read_only: bool,
    yes: bool,
    help: bool,
    version: bool,
    model: Option<String>,
    provider: Option<String>,
    env_file: Option<String>,
    approval: Option<String>,
    session: Option<String>,
    prompt: Vec<String>,
}

fn main() {
    if let Err(error) = run() {
        let code = if matches!(error, rpi::Error::Cancelled) {
            eprintln!("rpi: {error}");
            130
        } else {
            eprintln!("rpi: {error}");
            1
        };
        std::process::exit(code);
    }
}

fn run() -> Result<()> {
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
        return interactive::run(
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

fn parse_args(args: impl Iterator<Item = String>) -> Result<Cli> {
    let mut cli = Cli::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "-p" | "--print" => cli.print = true,
            "--resume" | "-r" => cli.resume = true,
            "--session" => cli.session = Some(next_value(&mut args, &arg)?),
            "--no-color" => cli.no_color = true,
            "--no-conventions" => cli.no_conventions = true,
            "--approval" => cli.approval = Some(next_value(&mut args, &arg)?),
            "--read-only" => cli.read_only = true,
            "--yes" => cli.yes = true,
            "-m" | "--model" => cli.model = Some(next_value(&mut args, &arg)?),
            "--provider" => cli.provider = Some(next_value(&mut args, &arg)?),
            "--env-file" => cli.env_file = Some(next_value(&mut args, &arg)?),
            "--" => {
                cli.prompt.extend(args);
                break;
            }
            other if other.starts_with('-') && other.len() > 1 => {
                if let Some((flag, value)) = other.split_once('=') {
                    let target = match flag {
                        "-m" | "--model" => &mut cli.model,
                        "--provider" => &mut cli.provider,
                        "--env-file" => &mut cli.env_file,
                        "--approval" => &mut cli.approval,
                        "--session" => &mut cli.session,
                        _ => {
                            return Err(Error::Config(format!(
                                "unknown option '{other}' (see --help)"
                            )));
                        }
                    };
                    if value.is_empty() {
                        return Err(Error::Config(format!("option '{flag}' requires a value")));
                    }
                    *target = Some(value.to_string());
                } else {
                    return Err(Error::Config(format!(
                        "unknown option '{other}' (see --help)"
                    )));
                }
            }
            other => cli.prompt.push(other.to_string()),
        }
    }
    Ok(cli)
}

fn next_value(
    args: &mut std::iter::Peekable<impl Iterator<Item = String>>,
    flag: &str,
) -> Result<String> {
    match args.next() {
        Some(value) if !value.starts_with('-') || value == "-" => Ok(value),
        _ => Err(Error::Config(format!("option '{flag}' requires a value"))),
    }
}

fn validate_cli_conflicts(cli: &Cli) -> Result<()> {
    if cli.resume && cli.session.is_some() {
        return Err(Error::Config(
            "cannot combine --resume with --session; specify only one".to_string(),
        ));
    }
    Ok(())
}

fn resolve_approval_override(cli: &Cli, base: ApprovalMode) -> Result<ApprovalMode> {
    let mut chosen: Option<ApprovalMode> = None;
    for candidate in [
        cli.approval
            .as_deref()
            .map(ApprovalMode::parse)
            .transpose()?,
        cli.read_only.then_some(ApprovalMode::ReadOnly),
        cli.yes.then_some(ApprovalMode::Auto),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(prev) = chosen
            && prev != candidate
        {
            return Err(Error::Config(
                "conflicting approval flags: specify only one of --approval, --read-only, or --yes"
                    .to_string(),
            ));
        }
        chosen = Some(candidate);
    }
    Ok(chosen.unwrap_or(base))
}

const HELP: &str = "\
rpi — a small, readable AI coding agent

USAGE:
    rpi                        interactive session in the current directory
    rpi -p \"<prompt>\"          one-shot answer on stdout
    rpi --resume               continue the latest session for this directory

OPTIONS:
    -p, --print                one-shot mode (also implied by a bare prompt)
    -r, --resume               resume the most recent session for this directory
        --session <ID>         resume a specific session (exact id or unique prefix)
    -m, --model <MODEL>        model id (overrides config/env)
        --provider <NAME>      openai | anthropic | mimo
        --env-file <PATH>      load variables from this file instead of ./.env
        --approval <MODE>      auto | ask | read-only (default auto)
        --read-only            alias for --approval read-only
        --yes                  alias for --approval auto
        --no-conventions       skip loading AGENTS.md / .rpi/rules.md / CLAUDE.md
        --no-color             disable ANSI colours
    -h, --help                 show this help
    -V, --version              print the version

CONFIGURATION (precedence: flags > env/.env > ~/.rpi/config.json > defaults):
    RPI_PROVIDER          openai | anthropic | mimo
                          (mimo = Xiaomi MiMo Token Plan, China cluster)
    RPI_MODEL             model id
    RPI_BASE_URL          API root including the version, e.g. http://localhost:11434/v1
    RPI_API_KEY           key for the configured provider
    RPI_MAX_TOKENS        default 8192
    RPI_TEMPERATURE       default 0.2
    RPI_MAX_STEPS         provider round-trips per turn, default 32
    RPI_TIMEOUT_SECS      HTTP read timeout, default 300
    RPI_MAX_RETRIES       retries on transient 429/5xx/network errors, default 2
    RPI_APPROVAL          auto | ask | read-only, default auto
    RPI_CONTEXT_WINDOW    override model context window size (alias: RPI_CONTEXT_TOKENS)
    RPI_AUTO_COMPACT      true/false, default true
    RPI_LOAD_CONVENTIONS  true/false, default true
    RPI_ALLOW_SHELL       true/false, default true
    RPI_PROXY             proxy URL; empty or 'none' disables environment proxies
    RPI_SYSTEM_PROMPT     override the built-in system prompt
    RPI_CONFIG            alternate config file path

    Fallback keys: OPENAI_API_KEY (openai), ANTHROPIC_API_KEY (anthropic),
    XIAOMI_TOKEN_PLAN_CN_API_KEY or MIMO_API_KEY (mimo).

DOTENV:
    rpi reads the nearest .env walking up from the working directory, then
    lets real environment variables win over it. Use --env-file PATH to pin an
    exact file. Put secrets in .env (already gitignored), never in Cargo.toml.

EXAMPLES:
    RPI_API_KEY=sk-... rpi
    rpi --provider anthropic -m claude-sonnet-4-5
    RPI_BASE_URL=http://localhost:11434/v1 RPI_MODEL=qwen3 rpi   # Ollama

    # MiMo Token Plan via .env:
    #   RPI_PROVIDER=mimo
    #   RPI_API_KEY=tp-...
    # then simply: rpi
    rpi -p \"summarise the failing test in src/lib.rs\"

SESSIONS:
    Transcripts are appended to ~/.rpi/sessions/<cwd-slug>/<timestamp>.jsonl.
    Inside the REPL: /help, /model, /approval, /undo, /tools, /session,
    /sessions, /resume, /usage, /context, /compact, /conventions, /system,
    /config, /clear, /exit.
";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_bare_prompt_and_flags() {
        let cli = parse(&[
            "-p",
            "--resume",
            "--no-color",
            "--model",
            "gpt-5",
            "hello",
            "world",
        ])
        .unwrap();
        assert!(cli.print);
        assert!(cli.resume);
        assert!(cli.no_color);
        assert_eq!(cli.model.as_deref(), Some("gpt-5"));
        assert_eq!(cli.prompt, vec!["hello", "world"]);
    }

    #[test]
    fn parses_equals_flag_syntax() {
        let cli = parse(&[
            "--model=claude-sonnet-4-5",
            "--provider=anthropic",
            "--env-file=/tmp/work.env",
        ])
        .unwrap();
        assert_eq!(cli.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(cli.provider.as_deref(), Some("anthropic"));
        assert_eq!(cli.env_file.as_deref(), Some("/tmp/work.env"));

        let short = parse(&["-m=qwen3"]).unwrap();
        assert_eq!(short.model.as_deref(), Some("qwen3"));
    }

    #[test]
    fn double_dash_passes_flag_like_words_as_prompt() {
        let cli = parse(&["--", "--not-a-flag", "-p"]).unwrap();
        assert!(!cli.print);
        assert_eq!(cli.prompt, vec!["--not-a-flag", "-p"]);
    }

    #[test]
    fn rejects_unknown_flags_and_missing_values() {
        let unknown = parse(&["--bogus"]).unwrap_err().to_string();
        assert!(unknown.contains("unknown option '--bogus'"), "{unknown}");

        let missing_space = parse(&["--model"]).unwrap_err().to_string();
        assert!(
            missing_space.contains("requires a value"),
            "{missing_space}"
        );

        let missing_eq = parse(&["--provider="]).unwrap_err().to_string();
        assert!(missing_eq.contains("requires a value"), "{missing_eq}");
    }

    #[test]
    fn parses_no_conventions_flag() {
        let cli = parse(&["--no-conventions", "-p", "hi"]).unwrap();
        assert!(cli.no_conventions);
        assert!(cli.print);
        assert_eq!(cli.prompt, vec!["hi"]);
    }

    #[test]
    fn parses_approval_and_session_flags() {
        let cli = parse(&["--approval=ask", "--session=170000", "--read-only", "--yes"]).unwrap();
        assert_eq!(cli.approval.as_deref(), Some("ask"));
        assert_eq!(cli.session.as_deref(), Some("170000"));
        assert!(cli.read_only);
        assert!(cli.yes);
    }

    #[test]
    fn rejects_conflicting_approval_and_session_flags() {
        let ro_yes = parse(&["--read-only", "--yes"]).unwrap();
        let err = resolve_approval_override(&ro_yes, ApprovalMode::Auto)
            .unwrap_err()
            .to_string();
        assert!(err.contains("conflicting approval flags"), "{err}");

        let app_yes = parse(&["--approval", "read-only", "--yes"]).unwrap();
        assert!(resolve_approval_override(&app_yes, ApprovalMode::Auto).is_err());

        let same = parse(&["--approval", "read-only", "--read-only"]).unwrap();
        assert_eq!(
            resolve_approval_override(&same, ApprovalMode::Auto).unwrap(),
            ApprovalMode::ReadOnly
        );

        let sess = parse(&["--resume", "--session", "123"]).unwrap();
        let err = validate_cli_conflicts(&sess).unwrap_err().to_string();
        assert!(
            err.contains("cannot combine --resume with --session"),
            "{err}"
        );
    }
}
