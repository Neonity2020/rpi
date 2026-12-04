# rpi

A small, readable AI coding agent for the terminal, written from scratch in Rust. `rpi` streams answers from an LLM, executes local tools in your working directory (files, search, shell), and persists every turn to an append-only JSONL transcript.

```text
$ rpi --repl
rpi 0.2.0 — gpt-4o-mini via openai
cwd /Users/me/project   tools read, write, edit, ls, grep, find, bash
session /Users/me/.rpi/sessions/Users-me-project_2a54bd67e49ec8a1/1796040835575.jsonl
type /help for commands, Ctrl+D to exit

rpi> why is the parser test failing?
⏺ grep {"pattern":"parse_","path":"src"}
  ⎿ grep: src/parser.rs:41:fn parse_header ... (3ms)
⏺ bash {"command":"cargo test parser"}
  ✗ bash: test parser::rejects_empty ... FAILED (1.2s)
The failure is …
```

See [CONTRIBUTION.md](CONTRIBUTION.md) if you want to understand the internals or contribute changes.

## Features

- **Self-contained**: synchronous Rust runtime with TLS via `rustls` and no OpenSSL system dependency.
- **Multi-provider streaming & retries**: speaks OpenAI Chat Completions (plus compatible gateways and local servers), Anthropic Messages, Xiaomi MiMo Token Plan, and DeepSeek over SSE, with automatic non-streaming JSON fallback and cancel-aware exponential backoff (`429`/`5xx`/transient I/O errors).
- **Approval modes & change visibility**: `auto`, `ask` (interactive confirmation with high-risk re-prompting), and `read-only` modes, inline colored unified diffs on `write`/`edit`, and a session `/undo` stack guarded against external modifications.
- **Project conventions loading**: automatically discovers `AGENTS.md`, `.rpi/rules.md`, `.rpi/instructions.md`, and `CLAUDE.md` from `~/.rpi/` and the repository root down to `cwd` (with per-file/total caps and `--no-conventions` opt-out).
- **Context governance**: ASCII + CJK-aware token budgeting, automatic Tier-1 pruning of stale tool outputs and Tier-2 conversation compaction before overflowing the model's context window, plus manual `/context` and `/compact`.
- **Built-in coding tools**: `read`, `write`, `edit`, `ls`, `grep`, `find`, and `bash`, with argument validation, panic containment, and Unix process-group reaping on timeout or `Ctrl+C`.
- **Resumable transcripts**: every message, tool call/result, and compaction checkpoint is appended to `~/.rpi/sessions/<cwd-slug>_<path-hash>/<unix-millis>.jsonl` and can be listed or resumed with `--resume`, `--session <ID>`, `/sessions`, and `/resume`. Older transcripts remain available when their recorded working directory matches the current workspace.
- **Interactive, scriptable & embeddable**: full-screen TUI, streaming REPL, one-shot mode (stdout/stderr split), and JSON-RPC 2.0 stdio server (`--mode rpc`) for editors and orchestrators.

## Installation

Requires Rust 1.89 or newer.

```bash
git clone https://github.com/Neonity2020/rpi.git
cd rpi
cargo build --release --locked  # binary at target/release/rpi
cargo install --path . --locked  # or install into ~/.cargo/bin/rpi
```

## Configuration

Precedence (highest to lowest):

1. **CLI flags** (`--provider`, `--model`, `--env-file`, `--approval`, `--read-only`, `--yes`, `--session`)
2. **Process environment variables** (`RPI_*` and provider fallback keys)
3. **`.env` file** (nearest `.env` walking up from the working directory, or `--env-file <PATH>`)
4. **Config file** (`$RPI_CONFIG` or `~/.rpi/config.json`)
5. **Built-in defaults**

> Provider-specific API key fallbacks (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `XIAOMI_TOKEN_PLAN_CN_API_KEY`, `MIMO_API_KEY`, `DEEPSEEK_API_KEY`) are resolved **after** CLI `--provider` overrides are applied, so passing `--provider anthropic` selects `ANTHROPIC_API_KEY` even if `OPENAI_API_KEY` is also exported.

### `.env` (recommended)

Copy `.env.example` to `.env` and fill in your key. `.env` is gitignored, and existing shell environment variables always take precedence over `.env`.

```bash
cp .env.example .env
$EDITOR .env      # set RPI_PROVIDER / RPI_API_KEY
rpi
```

To pin a specific file per project or account:

```bash
rpi --env-file ~/.config/rpi/work.env
```

### Providers & Examples

**OpenAI** (default provider, defaults to `gpt-4o-mini`):

```bash
export RPI_API_KEY=sk-...          # or OPENAI_API_KEY
rpi
```

**Anthropic** (requires an explicit model):

```bash
export ANTHROPIC_API_KEY=sk-ant-...
rpi --provider anthropic -m claude-sonnet-4-5
```

**Xiaomi MiMo Token Plan (China cluster)**:

```ini
# .env
RPI_PROVIDER=mimo
RPI_API_KEY=tp-...                 # Token Plan key (tp-/ttp-), not an sk- pay-as-you-go key
# RPI_MODEL=mimo-v2.6-flash        # optional: defaults to mimo-v2.6-pro
```

`mimo` resolves to `https://token-plan-cn.xiaomimimo.com/v1` and `mimo-v2.6-pro` over the OpenAI-compatible protocol. `XIAOMI_TOKEN_PLAN_CN_API_KEY` and `MIMO_API_KEY` are also accepted as key fallbacks.

**DeepSeek**:

```ini
# .env
RPI_PROVIDER=deepseek
RPI_API_KEY=sk-...
# RPI_MODEL=deepseek-flash       # optional, this is the default
```

`deepseek` uses `https://api.deepseek.com/v1` and defaults to `deepseek-flash` over the OpenAI-compatible protocol. Reasoning output streams as thinking text. `DEEPSEEK_API_KEY` is also accepted as a key fallback.

**MiniMax Token Plan / Coding Plan (China cluster)**:

```ini
# .env
RPI_PROVIDER=minimax
RPI_API_KEY=sk-cp-...              # Token Plan / Coding Plan subscription key
# RPI_MODEL=MiniMax-M3.1-Flash     # optional: defaults to MiniMax-M4 (also supports MiniMax-M2.7)
```

`minimax` resolves to `https://api.minimaxi.com/anthropic/v1` and `MiniMax-M4` over the Anthropic Messages protocol (with prompt caching and native thinking blocks). `MINIMAX_CN_API_KEY` and `MINIMAX_API_KEY` are also accepted as key fallbacks.

**Local models (Ollama / LM Studio)**:

```bash
RPI_BASE_URL=http://localhost:11434/v1 RPI_MODEL=qwen3 rpi      # Ollama
RPI_BASE_URL=http://localhost:1234/v1  RPI_MODEL=local rpi      # LM Studio
```

### JSON Config File

Partial configs are merged over built-in defaults at `~/.rpi/config.json` (or `$RPI_CONFIG`):

```json
{
  "provider": "openai",
  "model": "gpt-4o-mini",
  "api_key": "sk-...",
  "max_tokens": 8192,
  "temperature": 0.2,
  "timeout_secs": 300,
  "max_retries": 2,
  "approval": "ask",
  "allow_shell": true
}
```

### Environment Variables

| Variable | Description |
|---|---|
| `RPI_PROVIDER` | `openai` (any OpenAI-compatible API), `anthropic`, `mimo`, `deepseek`, or `minimax` |
| `RPI_MODEL` | Model identifier passed verbatim to the provider |
| `RPI_BASE_URL` | API root **including** the version segment (e.g. `http://localhost:11434/v1`) |
| `RPI_API_KEY` | API key for the active provider |
| `RPI_SYSTEM_PROMPT` | Override the built-in system prompt |
| `RPI_MAX_TOKENS` | Max output tokens per request (default `8192`) |
| `RPI_TEMPERATURE` | Sampling temperature in `0.0..=2.0` (default `0.2`) |
| `RPI_TIMEOUT_SECS` | HTTP response/read timeout in seconds, clamped `1..=3600` (default `300`) |
| `RPI_MAX_RETRIES` | Transient HTTP/network retry attempts, clamped `0..=5` (default `2`) |
| `RPI_MAX_STEPS` | Max provider round-trips per user turn, clamped `1..=200` (default `32`) |
| `RPI_CONTEXT_WINDOW` | Override model context window in tokens (alias: `RPI_CONTEXT_TOKENS`; min `4096`) |
| `RPI_AUTO_COMPACT` | `true`/`false` (default `true`); automatically prune/compact old turns near the context limit |
| `RPI_LOAD_CONVENTIONS` | `true`/`false` (default `true`); load `AGENTS.md`, `.rpi/rules.md`, `.rpi/instructions.md`, and `CLAUDE.md` |
| `RPI_APPROVAL` | `read-only`, `ask`, or `auto` (default `ask`); controls mutating tools (`write`, `edit`, `bash`) |
| `RPI_ALLOW_SHELL` | `true`/`false` (default `true`); set `false` to drop the `bash` tool |
| `RPI_PROXY` | Proxy URL (HTTP/HTTPS/SOCKS); empty (`RPI_PROXY=`), `none`, or `off` disables environment proxies |
| `RPI_CONFIG` | Alternate JSON config file path (overrides `~/.rpi/config.json`) |
| `NO_COLOR` | Disable ANSI colors when set |

Fallback key lookup when `RPI_API_KEY` and `config.json` `api_key` are unset: `OPENAI_API_KEY` (`openai`), `ANTHROPIC_API_KEY` (`anthropic`), `XIAOMI_TOKEN_PLAN_CN_API_KEY` then `MIMO_API_KEY` (`mimo`), `DEEPSEEK_API_KEY` (`deepseek`).

### Project Conventions

When `load_conventions` is enabled (the default), `rpi` discovers non-empty text files from outermost to innermost scope so project-local rules override broader ones:

1. `~/.rpi/AGENTS.md`, `~/.rpi/CLAUDE.md`
2. Repository ancestor directories from the nearest `.git` root down to `cwd` (if not inside a git repo, only `cwd` is scanned): `AGENTS.md`, `.rpi/rules.md`, `.rpi/instructions.md`, `CLAUDE.md`

Each file is capped at `32 KiB` and the combined section at `64 KiB`. Pass `--no-conventions` or set `RPI_LOAD_CONVENTIONS=false` to disable.

### Context Governance

`rpi` tracks system/conventions, tool schema, and conversation tokens (using both ASCII/CJK estimates and provider-reported `input_tokens`) against the model's context window (`1M` for MiMo / GPT-4.1 / Gemini, `200K` for Claude / o-series / GPT-5, `128K` default, or `RPI_CONTEXT_WINDOW` / `RPI_CONTEXT_TOKENS`). Before overflowing:

1. **Tier-1 pruning**: oversized historical `ToolResult` payloads outside the most recent 6 messages are replaced with compact previews while keeping `tool_use_id` intact.
2. **Tier-2 compaction**: at most once per turn, earlier turns are condensed at a safe plain-user boundary via an LLM summary—anchoring the `Original user goal` across repeated compactions (with a deterministic local fallback if summarization fails) and persisting a `"compaction"` checkpoint in the session JSONL.
3. **Tier-3 hard guard**: if the transcript still approaches 95% of the context window, the fewest oldest complete turn units (`user + assistant + tool_use/tool_result`) are dropped deterministically while preserving the recent turn.

## Usage

```bash
rpi                                     # full-screen TUI in a terminal
rpi --repl                              # line-based interactive REPL
rpi --tui                               # explicitly require a full-screen TUI
rpi --mode rpc                          # JSON-RPC 2.0 stdio server (see docs/rpc.md)
rpi -p "summarise src/lib.rs"           # one-shot mode, answer on stdout
rpi -p --output-format json "summarise" # one-shot mode, structured JSON on stdout
rpi -r                                  # resume the latest session for this directory
rpi --session 174                       # resume a session by ID or unique prefix
rpi --approval ask                      # confirm before write, edit, or bash
rpi --read-only -p "inspect src/"       # drop mutating tools from schema and execution
rpi --yes -p "apply fix"                # override RPI_APPROVAL=ask cleanly for scripts
rpi -m claude-sonnet-4-5 --provider anthropic
rpi --model=gpt-4o-mini --env-file=~/.config/rpi/work.env
rpi --no-conventions -p "list exported types"
rpi --no-color -p "list exported types"
rpi -- --flag-like-prompt-text
```

All value flags (`-m`/`--model`, `--provider`, `--env-file`, `--approval`, `--session`) accept both `--flag value` and `--flag=value` syntax. Use `-V`/`--version` for the version and `-h`/`--help` for CLI help. In one-shot mode, a session is saved after a successful turn or after a failed or interrupted turn that attempted a mutating tool. The latter retains tool results and a failure marker so `--resume` can show what happened. One-shot mode denies mutating tools in `ask` mode because it has no approval prompt. Use `--yes` to explicitly allow scripted mutations.

### Full-screen TUI

Run `rpi` in a terminal. Enter submits the prompt. Alt+Enter inserts a newline, and multiline paste stays in the draft until you send it. ↑/↓ browse prompt history. Alt+↑ and Alt+↓ move between lines of the current draft. Type `/` to filter commands, use ↑/↓ to select one, and press Tab to complete it.

Use `rpi --repl` for the line-based interface. When stdin or stdout is redirected, an invocation without a prompt uses the line-based interface automatically. `--tui` requires both streams to be connected to a terminal.

F1 opens the shortcuts panel. The mouse wheel scrolls the transcript, even while editing a prompt. Page Up and Page Down scroll by page. Scrolling to the bottom or pressing Ctrl+End resumes following live output. Tool calls render as compact Codex-style folded blocks (`+ N lines (^t to expand)`); press Ctrl+T or F2 to expand or collapse tool output across the transcript. With `--approval ask`, the approval panel shows the tool arguments, warnings, and any diff. Use `y` to allow once, `a` to allow for the session when offered, `n` to deny, and Esc to cancel.

Esc or Ctrl+C cancels an active turn and keeps its next-prompt draft. Esc closes an open panel first. With an empty prompt, two Ctrl+C presses within two seconds exit. Ctrl+D exits from an empty prompt. New conversations are saved after their first completed turn. `--resume` skips empty transcripts and `--session <ID>` opens a specific transcript.

### Interactive REPL Commands

| Command | Action |
|---|---|
| `/help` (`/?`) | Show REPL commands and keybindings |
| `/model` | Open the interactive model picker |
| `/model <model>` | Switch models on the active provider |
| `/model <provider> <model>` | Switch provider and model. Supported providers are `openai`, `anthropic`, `mimo`, and `deepseek`. |
| `/approval [mode]` (`/mode`) | Show or switch approval mode (`read-only`, `ask`, `auto`) |
| `/undo [n] [--force] \| drop` | Roll back the last `n` (default `1`) file `write`/`edit` changes or drop the top entry |
| `/tools` | List active tools under the current approval mode |
| `/session` | Show the current session file path and message count |
| `/sessions` | List saved sessions for the current working directory |
| `/resume <id>` | Switch to a saved session by ID or unique prefix |
| `/usage` (`/tokens`) | Show cumulative token usage and context utilization |
| `/context` | Detailed context window budget breakdown |
| `/compact [focus]` | Summarize earlier turns now and write a compaction checkpoint |
| `/conventions [reload]` | List loaded project convention files or re-scan from disk |
| `/system` | Print the active system prompt (including conventions) |
| `/config` | Show effective configuration (with API key masked) and config path |
| `/clear` | Reset conversation state, undo history, and start a new session file |
| `/exit` (`/quit`, `/q`) | Exit `rpi` |

The picker lists the current model, recent selections in this session, the startup model, and built-in defaults. Use ↑/↓ to select, Enter to apply, or Esc to close. Choose **Enter a model ID…** for any other model.

For example, `/model anthropic claude-sonnet-4-5` switches to Anthropic in the current conversation. The new provider receives the conversation history on the next prompt. The startup provider keeps its configured endpoint and API key. Other providers use their default endpoints and provider-specific environment keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `XIAOMI_TOKEN_PLAN_CN_API_KEY` / `MIMO_API_KEY`, or `DEEPSEEK_API_KEY`).

`Ctrl+C` has two distinct jobs:

| Where | First `Ctrl+C` | Second `Ctrl+C` |
|---|---|---|
| While the model is answering | aborts that turn (tools, transcript entry and session write are discarded), rpi stays alive | — |
| At the prompt | clears the current line and hints once | within 2s exits rpi |

`Ctrl+D` exits immediately. `↑`/`↓` walk persistent input history stored in
`~/.rpi/history.txt`.

Interruption is cooperative: the turn runs on a worker thread and the REPL
polls a cancellation flag every 25 ms, so returning to the prompt is immediate
even if a provider stream or `bash` subprocess is still running. Running `bash`
commands also poll the cancellation flag and terminate their process group on
Unix, while a detached provider request stops at its next event (or HTTP timeout)
without blocking the next turn.

## Built-in Tools

| Tool | Purpose | Key Arguments |
|---|---|---|
| `read` | Read a text file with line numbers | `path`, `offset`, `limit` |
| `write` | Create or overwrite a file (auto-creating parents) | `path`, `content` |
| `edit` | Exact byte-for-byte string replacement | `path`, `old_string`, `new_string`, `replace_all` |
| `ls` | List directory entries (directories first) | `path`, `limit` |
| `grep` | Regex search over file contents | `pattern`, `path`, `glob`, `ignore_case`, `max_results` |
| `find` | Wildcard (`*`, `?`) search on file names | `pattern`, `path`, `limit` |
| `bash` | Execute `sh -c` (`cmd /C` on Windows) with timeout | `command`, `timeout_ms`, `cwd` |

### Safety & Reliability Properties

- **Self-correcting tool errors**: invalid arguments, missing files, or ambiguous edits return structured `is_error: true` tool results so the model can recover without aborting the turn.
- **Panic containment**: `ToolRegistry::run` wraps tool execution in `catch_unwind` and converts panics into tool errors.
- **Bounded outputs**: every tool result is clipped head-and-tail to `32 KiB` (`MAX_TOOL_OUTPUT`) before reaching the model.
- **Safe search & edits**: `grep` and `find` respect `.gitignore` rules, skip `.git`, `node_modules`, `target`, and other build directories, ignore symlinks (preventing cycles), and skip binary files; `edit` enforces strict UTF-8 so non-UTF-8 files are never silently corrupted.
- **Deadlock-free & interruptible shell execution**: `bash` drains stdout and stderr concurrently on background threads, polls `Ctrl+C` cancellation while running, and on Unix places commands in their own `process_group(0)` so timeout or cancellation kills the entire process tree (`SIGKILL` on `-pid`).
- **Approval & undo safety**: `read-only` strips mutating tools from both schemas and runtime execution; `ask` prompts before `write`/`edit`/`bash` with inline diffs and disables `[a]lways` for high-risk actions (outside-`cwd` paths or destructive shell commands); `/undo` verifies FNV-1a hashes so external edits are never silently overwritten.
- **Transient failure resilience**: HTTP `429`/`500`/`502`/`503`/`529` responses and transient I/O errors are retried with bounded exponential backoff (honoring `Retry-After` up to 30s and `Ctrl+C`) when no response tokens have been emitted yet.
- **Filesystem scope**: `allow_shell: false` removes the `bash` tool from the schema; `read`, `write`, and `edit` run with the user's normal filesystem permissions and flag paths outside `cwd` as high-risk under `ask` mode.

## Architecture

```text
main.rs (CLI flags) ──▶ Config ──▶ provider::build ─┐
                                                    ├──▶ Agent::run_turn ──▶ Ui (streaming + diffs)
ToolRegistry (read/write/edit/ls/grep/find/bash) ───┘          │
                                                               └──▶ Session (append-only JSONL)
```

- [`src/core/`](src/core/mod.rs) — provider-neutral messages/content blocks (`model.rs`), flat `Error`/`Result` (`error.rs`), and bounded LCS unified diff + FNV-1a hashing (`diff.rs`).
- [`src/config/`](src/config/mod.rs) — multi-source config loading (`mod.rs`, `env.rs`, `presets.rs`) and project instruction discovery (`conventions.rs`).
- [`src/provider/`](src/provider/mod.rs) — wire adapters for OpenAI (`openai.rs`) and Anthropic (`anthropic.rs`), retryable HTTP/transport classification, and a shared WHATWG-compliant SSE parser (`sse.rs`).
- [`src/tools/`](src/tools/mod.rs) — `Tool` trait, panic-safe `ToolRegistry`, and built-in filesystem (`fs/`), search (`search.rs`), and shell (`shell.rs`) tools.
- [`src/runtime/`](src/runtime/mod.rs) — synchronous `Agent` loop (`agent/`), approval modes (`approval.rs`), 3-tier context governance (`context/`), and append-only JSONL sessions (`session.rs`).
- [`src/cli/`](src/cli/mod.rs) — CLI argument parsing (`args.rs`), `Ui` trait (`ui.rs`: `StreamUi` / `PlainUi`), and `rustyline`-backed REPL + slash commands (`repl/`).

See [`docs/architecture.md`](docs/architecture.md) for the full layered dependency diagram.

Deliberately out of scope for now: image/multimodal inputs, MCP servers,
subagents, and multi-provider failover.

Cancellation boundary: `Ctrl+C` aborts in-flight model requests (including
retry backoff waits) and cancels running `bash` process groups on Unix; fast
in-process filesystem/search tools complete before the next cancel check.

## Development

```bash
cargo test                                       # unit + integration tests
cargo clippy --all-targets -- -D warnings        # lint with warnings denied
cargo fmt --check                                # formatting check
cargo build && ./scripts/verify/smoke.sh         # drive the real binary against scripts/verify/mock_server.py
python3 scripts/verify/ctrlc_probe.py            # pty regression probe for Ctrl+C semantics
```

You can also run the standalone mock provider manually with no API key or network access:

```bash
python3 scripts/verify/mock_server.py --port 8931 &
RPI_BASE_URL=http://127.0.0.1:8931/v1 RPI_MODEL=mock ./target/debug/rpi -p "hi"
```

For contributor guidelines, codebase conventions, and PR checklists, see [CONTRIBUTION.md](CONTRIBUTION.md).

## License

MIT
