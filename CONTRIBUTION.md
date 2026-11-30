# Contributing to rpi

Thanks for your interest in contributing to `rpi`! This guide covers the project's design philosophy, codebase layout, local verification workflow, and common extension patterns.

## Design Philosophy

`rpi` aims to stay **small, readable, and dependency-light**:

- **Synchronous core**: There is no async runtime (`tokio` / `async-std`). Blocking HTTP streaming (`ureq`) and sequential tool execution keep the control flow easy to trace and debug.
- **Minimal dependencies**: `Cargo.toml` currently uses 7 direct crates (`ctrlc`, `dotenvy`, `regex`, `rustyline`, `serde`, `serde_json`, `ureq` with `rustls` + `socks-proxy`). Please justify any new dependency carefully—avoid heavy transitive trees or native C/OpenSSL requirements.
- **Thin binary, testable library**: Everything testable lives in the `rpi` library crate (`src/lib.rs`); `src/main.rs` is limited to CLI flag parsing and top-level wiring.
- **Fail gracefully to the model**: Tool argument or execution errors should produce `ToolOutcome::err(...)` rather than panicking or aborting the session, allowing the LLM to self-correct.

## Prerequisites & Local Setup

- **Rust**: Stable toolchain ≥ `1.85` (Edition 2024).
- **Python 3 & Bash**: Required to run the mock provider (`scripts/mock_server.py`) and end-to-end smoke script (`scripts/smoke.sh`).

```bash
git clone https://github.com/Neonity2020/rpi.git
cd rpi
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo build && ./scripts/smoke.sh
```

## Codebase Map

| Path | Responsibility |
|---|---|
| [`src/lib.rs`](src/lib.rs) | Crate root and public module/type re-exports |
| [`src/main.rs`](src/main.rs) | Hand-rolled CLI parser, dotenv bootstrap, interactive vs. one-shot dispatch |
| [`src/config.rs`](src/config.rs) | Partial JSON config merge, `RPI_*` env parsing, provider key fallbacks, validation, key masking |
| [`src/error.rs`](src/error.rs) | Flat `Error` enum, `Result<T>` alias, UTF-8-safe `clip` helper |
| [`src/model.rs`](src/model.rs) | Provider-neutral `Role`, `ContentBlock`, `Message`, and `Usage` types |
| [`src/conventions.rs`](src/conventions.rs) | Project convention discovery (`AGENTS.md`, `.rpi/rules.md`, `.rpi/instructions.md`, `CLAUDE.md`) with canonical dedup & size caps |
| [`src/context.rs`](src/context.rs) | Model context windows, ASCII/CJK token estimation, Tier-1 pruning, Tier-2 safe split & compaction, Tier-3 turn dropping |
| [`src/approval.rs`](src/approval.rs) | `ApprovalMode` (`read-only`/`ask`/`auto`), high-risk path/command assessment, tool diff previews |
| [`src/diff.rs`](src/diff.rs) | Bounded LCS unified diff formatter and FNV-1a content hashing for `/undo` conflict checks |
| [`src/agent.rs`](src/agent.rs) | Core `Agent::run_turn` loop (`Provider` ↔ `ToolRegistry`), approval gating, `/undo` stack, transient retries, auto-governance |
| [`src/provider/mod.rs`](src/provider/mod.rs) | `Provider` trait, `http_agent` builder (timeouts & proxy control), `parse_tool_input`, error formatting |
| [`src/provider/sse.rs`](src/provider/sse.rs) | Pull-based WHATWG Server-Sent Events parser shared by streaming providers |
| [`src/provider/openai.rs`](src/provider/openai.rs) | OpenAI Chat Completions wire adapter (used by `openai` and `mimo`, streaming + JSON fallback) |
| [`src/provider/anthropic.rs`](src/provider/anthropic.rs) | Anthropic Messages wire adapter (`/v1/messages`, tool result folding, thinking suppression) |
| [`src/tools/mod.rs`](src/tools/mod.rs) | `Tool` trait, panic-containing `ToolRegistry`, argument helpers, `clip_output`, strict UTF-8 / binary checks |
| [`src/tools/fs.rs`](src/tools/fs.rs) | `read`, `write`, `edit`, and `ls` tools |
| [`src/tools/search.rs`](src/tools/search.rs) | `grep` and `find` tools with `SKIP_DIRS` and symlink cycle protection |
| [`src/tools/shell.rs`](src/tools/shell.rs) | `bash` tool with concurrent stdout/stderr draining and deadline kill |
| [`src/session.rs`](src/session.rs) | Append-only JSONL session persistence (`~/.rpi/sessions/<slug>/<millis>.jsonl`) |
| [`src/ui.rs`](src/ui.rs) | `Ui` trait, `Style` ANSI helper, `StreamUi` (REPL), and `PlainUi` (one-shot stdout/stderr split) |
| [`src/interactive.rs`](src/interactive.rs) | `rustyline`-based REPL, slash commands, rollback on failed turns |
| [`tests/http_e2e.rs`](tests/http_e2e.rs) | Loopback TCP HTTP end-to-end tests for both OpenAI and Anthropic wire formats |
| [`scripts/mock_server.py`](scripts/mock_server.py) | Local mock HTTP server speaking OpenAI and Anthropic SSE |
| [`scripts/smoke.sh`](scripts/smoke.sh) | Binary-level smoke suite (wire formats, resume, `.env`, `--env-file`, precedence) |

## Testing & Quality Gates

All pull requests should pass these checks with zero warnings and zero skipped assertions:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build && ./scripts/smoke.sh
```

### Testing Conventions

- **No network access**: Never rely on external APIs or real credentials in tests.
  - Use `provider::offline_agent()` for provider unit tests.
  - Use loopback `TcpListener::bind("127.0.0.1:0")` servers in `tests/http_e2e.rs`, with non-blocking accept timeouts so failed client turns cannot deadlock server threads.
- **Isolated filesystem state**: Use `crate::tools::test_support::temp_workspace` (or `Session::create_in`) for filesystem and session tests so parallel tests never collide or touch `$HOME/.rpi`.
- **Avoid mutating process env in parallel tests**: Prefer `Config::apply_env_with` / `Config::apply_provider_key_fallback_with` with a closure lookup instead of calling `std::env::set_var` across tests.

## Common Contribution Patterns

### Adding a Built-in Tool

1. Implement the `Tool` trait in `src/tools/` (use `object_schema(...)` with `"additionalProperties": false` for strict parameter schemas).
2. Validate arguments with `required_str`, `optional_str`, `optional_u64`, and `optional_bool`; return `ToolOutcome::err(...)` on invalid input or I/O failures.
3. Rely on `ToolRegistry::run` for panic containment and `MAX_TOOL_OUTPUT` (32 KiB) clipping—and apply `clip_output` inside the tool too if it can produce large output when called directly.
4. Register the tool in `ToolRegistry::builtin` in [`src/tools/mod.rs`](src/tools/mod.rs) and add unit tests covering both success and error paths.

### Adding a Provider or Preset

- **OpenAI-compatible preset** (like `mimo`):
  1. Add the provider constant, `default_base_url`, `default_model`, key fallback candidates, and `validate()` branch in [`src/config.rs`](src/config.rs).
  2. Route it to `OpenAiProvider` in `provider::build` ([`src/provider/mod.rs`](src/provider/mod.rs)) and update CLI hints in [`src/main.rs`](src/main.rs).
- **New wire protocol**:
  1. Implement `Provider` in `src/provider/<name>.rs`, reusing `http_agent(config)`, `SseReader`, `http_error`, and `parse_tool_input`.
  2. Emit incremental `StreamEvent`s (`Text`, `Thinking`, `ToolUseStart`, `ToolUseArgs`) and return an authoritative `StreamOutcome`.
  3. Add unit tests for streaming, non-streaming fallback, error payloads, and message translation, plus a loopback wire test in [`tests/http_e2e.rs`](tests/http_e2e.rs) (and [`scripts/mock_server.py`](scripts/mock_server.py) if applicable).

### Modifying UI or REPL Behavior

- Keep formatting and terminal I/O out of [`src/agent.rs`](src/agent.rs)—communicate purely through the `Ui` trait.
- Keep `PlainUi` pipe-safe: assistant answer text goes to `stdout`, while tool activity and notices go to `stderr`, without spurious blank lines on tool-only turns.
- Accept `&mut dyn Ui` in REPL command handlers so slash commands remain unit-testable without a TTY.

## Code Style & Security Rules

- Format everything with `cargo fmt` and keep `cargo clippy --all-targets -- -D warnings` clean.
- Always slice or truncate strings on valid UTF-8 `char` boundaries (`is_char_boundary` or `chars()`), never raw byte indices.
- Preserve the flat `crate::error::Error` design—avoid introducing heavyweight error crates.
- Never commit `.env` files, real API keys, or recorded session transcripts. Put any local test fixtures in temporary directories.

## Issues & Pull Requests

- **Discuss scope changes first**: Before implementing features intentionally excluded from the current scope (e.g. MCP, subagents, async runtime migration, or image inputs), open an issue to align on design and complexity budget.
- **Keep PRs focused**: One fix or feature per PR with clear commit messages (e.g. `feat(tools): ...`, `fix(provider): ...`, `docs: ...`).
- **PR checklist**:
  - [ ] Added or updated tests for the changed behavior
  - [ ] `cargo fmt --check` passes
  - [ ] `cargo clippy --all-targets -- -D warnings` passes
  - [ ] `cargo test` passes
  - [ ] `cargo build && ./scripts/smoke.sh` passes
  - [ ] Updated `README.md` / CLI `--help` if user-facing flags, env vars, or commands changed

By contributing to `rpi`, you agree that your contributions will be licensed under the [MIT License](Cargo.toml).
