//! Hand-rolled CLI argument parser, conflict checks, and help text.
//!
//! Keeping flag parsing dependency-free means `--help` works in a baseline
//! build and every option is visible in one file.

use crate::approval::ApprovalMode;
use crate::error::{Error, Result};

/// Parsed command-line options for one `rpi` invocation.
#[derive(Default, Debug)]
pub struct Cli {
    pub print: bool,
    pub tui: bool,
    pub repl: bool,
    pub resume: bool,
    pub mode: Option<String>,
    pub no_color: bool,
    pub no_conventions: bool,
    pub read_only: bool,
    pub yes: bool,
    pub help: bool,
    pub version: bool,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub env_file: Option<String>,
    pub approval: Option<String>,
    pub session: Option<String>,
    pub output_format: Option<String>,
    pub prompt: Vec<String>,
}

/// Parse CLI arguments (excluding `argv[0]`).
pub fn parse_args(args: impl Iterator<Item = String>) -> Result<Cli> {
    let mut cli = Cli::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => cli.help = true,
            "-V" | "--version" => cli.version = true,
            "-p" | "--print" => cli.print = true,
            "--tui" => cli.tui = true,
            "--repl" => cli.repl = true,
            "--mode" => cli.mode = Some(next_value(&mut args, &arg)?),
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
            "--output-format" => cli.output_format = Some(next_value(&mut args, &arg)?),
            "--" => {
                cli.prompt.extend(args);
                break;
            }
            other if other.starts_with('-') && other.len() > 1 => {
                if let Some((flag, value)) = other.split_once('=') {
                    let target = match flag {
                        "-m" | "--model" => &mut cli.model,
                        "--provider" => &mut cli.provider,
                        "--mode" => &mut cli.mode,
                        "--env-file" => &mut cli.env_file,
                        "--approval" => &mut cli.approval,
                        "--session" => &mut cli.session,
                        "--output-format" => &mut cli.output_format,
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

/// Reject mutually exclusive CLI flags.
pub fn validate_cli_conflicts(cli: &Cli) -> Result<()> {
    if cli.tui && cli.repl {
        return Err(Error::Config("cannot combine --tui with --repl".into()));
    }
    if let Some(mode) = cli.mode.as_deref()
        && mode != "rpc"
    {
        return Err(Error::Config(format!(
            "unknown mode '{mode}' (expected 'rpc')"
        )));
    }
    if cli.mode.is_some() && (cli.tui || cli.repl || cli.print || !cli.prompt.is_empty()) {
        return Err(Error::Config(
            "--mode rpc cannot be combined with terminal modes or a prompt".into(),
        ));
    }
    if (cli.tui || cli.repl) && (cli.print || !cli.prompt.is_empty()) {
        let flag = if cli.tui { "--tui" } else { "--repl" };
        return Err(Error::Config(format!(
            "{flag} requires an interactive session without a command-line prompt"
        )));
    }
    if cli.resume && cli.session.is_some() {
        return Err(Error::Config(
            "cannot combine --resume with --session; specify only one".to_string(),
        ));
    }
    if let Some(format) = cli.output_format.as_deref() {
        match format {
            "text" | "json" => {}
            other => {
                return Err(Error::Config(format!(
                    "unknown output format '{other}' (expected 'text' or 'json')"
                )));
            }
        }
        if cli.mode.is_some() || cli.tui || cli.repl {
            return Err(Error::Config(
                "--output-format can only be used in one-shot print mode".into(),
            ));
        }
    }
    Ok(())
}

/// Resolve `--approval`, `--read-only`, and `--yes` against the base config mode.
pub fn resolve_approval_override(cli: &Cli, base: ApprovalMode) -> Result<ApprovalMode> {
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

pub const HELP: &str = "\
rpi — a small, readable AI coding agent

USAGE:
    rpi --mode rpc               JSONL JSON-RPC server on stdin/stdout

    rpi                        full-screen session in an interactive terminal
    rpi -p \"<prompt>\"          one-shot answer on stdout
    rpi --resume               continue the latest session for this directory

OPTIONS:
    -p, --print                one-shot mode (also implied by a bare prompt)
    -r, --resume               resume the most recent session for this directory
        --session <ID>         resume a specific session (exact id or unique prefix)
        --tui                  explicitly require the full-screen interface
        --repl                 use the line-based interactive interface
    -m, --model <MODEL>        model id (overrides config/env)
        --provider <NAME>      openai | anthropic | mimo | deepseek | minimax
        --env-file <PATH>      load variables from this file instead of ./.env
        --approval <MODE>      auto | ask | read-only (default auto)
        --read-only            alias for --approval read-only
        --yes                  alias for --approval auto
        --no-conventions       skip loading AGENTS.md / .rpi/rules.md / CLAUDE.md
        --no-color             disable ANSI colours
        --output-format <FMT>  text | json (for one-shot mode, default text)
    -h, --help                 show this help
    -V, --version              print the version

CONFIGURATION (precedence: flags > env/.env > ~/.rpi/config.json > defaults):
    RPI_PROVIDER          openai | anthropic | mimo | deepseek | minimax
                          (mimo = Xiaomi MiMo Token Plan, minimax = MiniMax Token Plan, China cluster)
    RPI_MODEL             model id
    RPI_BASE_URL          API root including the version, e.g. http://localhost:11434/v1
    RPI_API_KEY           key for the configured provider
    RPI_MAX_TOKENS        default 8192
    RPI_TEMPERATURE       default 0.2
    RPI_TIMEOUT_SECS      HTTP read timeout, default 300
    RPI_MAX_RETRIES       retries on transient 429/5xx/network errors, default 2
    RPI_MAX_STEPS         max provider round-trips per turn (1..=200), default 32
    RPI_APPROVAL          auto | ask | read-only, default auto
    RPI_CONTEXT_WINDOW    override model context window size (alias: RPI_CONTEXT_TOKENS)
    RPI_AUTO_COMPACT      true/false, default true
    RPI_LOAD_CONVENTIONS  true/false, default true
    RPI_ALLOW_SHELL       true/false, default true
    RPI_PROXY             proxy URL; empty or 'none' disables environment proxies
    RPI_SYSTEM_PROMPT     override the built-in system prompt
    RPI_CONFIG            alternate config file path

    Fallback keys: OPENAI_API_KEY (openai), ANTHROPIC_API_KEY (anthropic),
    XIAOMI_TOKEN_PLAN_CN_API_KEY or MIMO_API_KEY (mimo), DEEPSEEK_API_KEY (deepseek),
    MINIMAX_CN_API_KEY or MINIMAX_API_KEY (minimax).

DOTENV:
    rpi reads the nearest .env walking up from the working directory, then
    lets real environment variables win over it. Use --env-file PATH to pin an
    exact file. Put secrets in .env (already gitignored), never in Cargo.toml.

EXAMPLES:
    RPI_API_KEY=sk-... rpi
    rpi --provider anthropic -m claude-sonnet-4-5
    RPI_BASE_URL=http://localhost:11434/v1 RPI_MODEL=qwen3 rpi   # Ollama
    rpi --provider deepseek -m deepseek-flash

    # MiMo Token Plan via .env:
    #   RPI_PROVIDER=mimo
    #   RPI_API_KEY=tp-...
    # then simply: rpi
    rpi -p \"summarise the failing test in src/lib.rs\"

SESSIONS:
    Transcripts are appended to ~/.rpi/sessions/<cwd-slug>_<path-hash>/<timestamp>.jsonl.
    Inside the REPL: /help, /model, /approval, /undo, /tools, /session,
    /sessions, /resume, /usage, /context, /compact, /conventions, /system,
    /config, /clear, /exit.
    Use /model to open the model picker, or /model <model> to switch directly.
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

    #[test]
    fn explicit_interactive_modes_are_exclusive() {
        for args in [
            &["--tui", "--repl"][..],
            &["--repl", "-p", "hello"],
            &["--tui", "hello"],
        ] {
            assert!(validate_cli_conflicts(&parse(args).unwrap()).is_err());
        }
        for args in [&["--repl", "--resume"][..], &["--tui", "--session", "123"]] {
            assert!(validate_cli_conflicts(&parse(args).unwrap()).is_ok());
        }
    }

    #[test]
    fn validates_output_format_flag() {
        let ok = parse(&["--output-format=json", "-p", "hi"]).unwrap();
        assert_eq!(ok.output_format.as_deref(), Some("json"));
        assert!(validate_cli_conflicts(&ok).is_ok());

        let bad = parse(&["--output-format", "yaml", "-p", "hi"]).unwrap();
        assert!(validate_cli_conflicts(&bad).is_err());

        let conflict = parse(&["--output-format", "json", "--tui"]).unwrap();
        assert!(validate_cli_conflicts(&conflict).is_err());
    }
}
