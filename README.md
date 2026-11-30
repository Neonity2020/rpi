# rpi

A small, readable AI coding agent for the terminal, written from scratch in
Rust. `rpi` streams an answer from an LLM, runs tools in your working directory
(files, search, shell), and persists every turn to a JSONL transcript.

```
$ rpi
rpi 0.1.0 — gpt-4o-mini via openai
cwd /Users/me/project   tools read, write, edit, ls, grep, find, bash
session /Users/me/.rpi/sessions/Users-me-project/1796040835575.jsonl
type /help for commands, Ctrl+D to exit

rpi> why is the parser test failing?
⏺ grep {"pattern":"parse_","path":"src"}
  ⎿ grep: src/parser.rs:41:fn parse_header ...
⏺ bash {"command":"cargo test parser"}
  ⎿ bash: test parser::rejects_empty ... FAILED (1.2s)
The failure is …
```

## Install

```bash
cd rpi
cargo build --release          # binary at target/release/rpi
cargo install --path .         # or install into ~/.cargo/bin/rpi
```

Requires a stable Rust toolchain (edition 2024, Rust ≥ 1.85).

## Configure

Precedence: CLI flags > real environment variables > `./.env` > `~/.rpi/config.json` > defaults.

### `.env` (recommended)

Copy `.env.example` to `.env` and fill in your key. `rpi` loads the nearest
`.env` walking up from the working directory before reading configuration, so
nothing has to be exported. Real environment variables always win over the
file, and `.env` is gitignored.

```bash
cp .env.example .env
$EDITOR .env      # set RPI_API_KEY
rpi
```

Explicit file (useful for per-project or per-account configs):

```bash
rpi --env-file ~/.config/rpi/work.env
```

### Xiaomi MiMo Token Plan (China subscription)

`provider = mimo` already implies the China cluster endpoint and current model:

```ini
# .env
RPI_PROVIDER=mimo
RPI_API_KEY=tp-...        # Token Plan key (tp-/ttp-), not an sk- pay-as-you-go key
# RPI_MODEL=mimo-v2.6-flash   # optional: cheaper/faster sibling
```

This resolves to `https://token-plan-cn.xiaomimimo.com/v1` +
`mimo-v2.6-pro` (1M context, 128K max output) over the OpenAI-compatible
protocol. `XIAOMI_TOKEN_PLAN_CN_API_KEY` / `MIMO_API_KEY` are also accepted as
key fallbacks, matching the Pi ecosystem. Because `mimo` is just the OpenAI
wire format with defaults, any other OpenAI-compatible endpoint keeps working
through `RPI_BASE_URL`.

### Shell environment

```bash
export RPI_API_KEY=sk-...          # or OPENAI_API_KEY / ANTHROPIC_API_KEY
export RPI_MODEL=gpt-4o-mini
rpi
```

Or a config file:

```json
{
  "provider": "openai",
  "model": "gpt-4o-mini",
  "api_key": "sk-...",
  "max_tokens": 8192,
  "temperature": 0.2,
  "max_steps": 32,
  "timeout_secs": 300,
  "allow_shell": true
}
```

| Variable | Meaning |
|---|---|
| `RPI_PROVIDER` | `openai` (any OpenAI-compatible API), `anthropic`, or `mimo` (MiMo Token Plan, China) |
| `RPI_MODEL` | model id, passed through verbatim |
| `RPI_BASE_URL` | API root **including** the version, e.g. `http://localhost:11434/v1` |
| `RPI_API_KEY` | key for the configured provider |
| `RPI_MAX_TOKENS`, `RPI_TEMPERATURE`, `RPI_MAX_STEPS`, `RPI_TIMEOUT_SECS` | generation limits |
| `RPI_ALLOW_SHELL` | set `false` to drop the `bash` tool entirely |
| `RPI_PROXY` | proxy URL; `RPI_PROXY=` or `none` disables environment proxies |
| `RPI_CONFIG` | alternate config file path |

Key fallbacks when `RPI_API_KEY` is unset: `OPENAI_API_KEY` (openai),
`ANTHROPIC_API_KEY` (anthropic), `XIAOMI_TOKEN_PLAN_CN_API_KEY` then
`MIMO_API_KEY` (mimo). With no model configured, `openai` defaults to
`gpt-4o-mini` and `mimo` to `mimo-v2.6-pro`; `anthropic` requires an explicit
model because its catalogue moves quickly.

Local models work through the OpenAI-compatible path:

```bash
RPI_BASE_URL=http://localhost:11434/v1 RPI_MODEL=qwen3 rpi      # Ollama
RPI_BASE_URL=http://localhost:1234/v1  RPI_MODEL=local rpi      # LM Studio
```

## Usage

```bash
rpi                          # interactive session (default)
rpi -p "summarise src/lib.rs"  # one-shot, answer on stdout
rpi --resume                 # continue the latest session for this directory
rpi -m claude-sonnet-4-5 --provider anthropic
rpi --env-file ~/.config/rpi/work.env
rpi --no-color
```

Slash commands inside the REPL: `/help`, `/model [name]`, `/tools`,
`/session`, `/usage`, `/system`, `/config`, `/clear`, `/exit`.
Ctrl+C clears the current input line, Ctrl+D exits, ↑/↓ walk the history in
`~/.rpi/history.txt`.

## Tools

| Tool | Purpose |
|---|---|
| `read` | read a file with line numbers (`offset`, `limit`) |
| `write` | create/overwrite a file, creating parent directories |
| `edit` | replace an exact string (unique match unless `replace_all`) |
| `ls` | list a directory, directories first |
| `grep` | regex search over file contents (`glob`, `ignore_case`, `max_results`) |
| `find` | glob match on file names |
| `bash` | run `sh -c` with a timeout; stdout/stderr and exit code are returned |

Safety properties worth knowing:

- tool arguments are validated and failures come back to the model as tool
  errors, so a bad call self-corrects instead of aborting the turn;
- a panicking tool is caught and reported, never fatal;
- `grep`/`find` skip `.git`, `node_modules`, `target` and similar directories,
  ignore symlinked directories (no cycles), and skip binary files;
- tool output is clipped head-and-tail (32 KiB) before it reaches the model;
- `bash` output is drained concurrently (no pipe deadlock) and the process is
  killed at the deadline. Descendants of the shell are not reaped;
- `allow_shell: false` removes the `bash` tool from the schema entirely (file
  `write`/`edit` tools remain available; `read`/`write`/`edit` operate with the
  user's normal filesystem permissions and are not confined to `cwd`).

## How it works

```
main.rs (flags) → Config → provider::build ─┐
                                            ├→ Agent::run_turn ─→ Ui (streams tokens)
ToolRegistry (read/write/edit/ls/grep/find/bash) ┘        │
                                                          └→ Session (JSONL append)
```

- `src/agent.rs` — the loop: ask the provider, execute requested tools, append
  results, repeat until the model answers without tool calls (`max_steps` caps
  runaway loops).
- `src/provider/` — one file per wire format, plus a shared SSE reader.
  `openai.rs` also accepts non-streaming JSON responses; `anthropic.rs` folds
  tool results into user turns and never replays thinking blocks.
- `src/tools/` — the `Tool` trait, registry with panic containment, and the
  built-in file/shell/search tools.
- `src/session.rs` — append-only JSONL under
  `~/.rpi/sessions/<cwd-slug>/<millis>.jsonl`, one line per message; malformed
  lines are skipped rather than failing the load.
- `src/ui.rs` — `StreamUi` for humans, `PlainUi` for pipes, both driven by the
  `Ui` trait.
- `src/interactive.rs` — the REPL on top of `rustyline`.

Deliberately not included (yet): context compaction, image input, MCP,
subagents, multi-provider failover, tool-call cancellation mid-flight.

## Development

```bash
cargo test                 # unit + loopback HTTP end-to-end tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
./scripts/smoke.sh         # drive the real binary against scripts/mock_server.py
```

`scripts/smoke.sh` covers both wire formats, session resume, `.env` loading and
environment precedence using `scripts/mock_server.py`, which speaks both wire
formats with a scripted tool call. No API key or network is involved:

```bash
python3 scripts/mock_server.py --port 8931 &
RPI_BASE_URL=http://127.0.0.1:8931/v1 RPI_MODEL=mock ./target/debug/rpi -p "hi"
```
