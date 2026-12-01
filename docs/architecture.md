# rpi Architecture

`rpi` is structured as a single Rust crate organized into five strict, unidirectional layers so new providers, tools, governance rules, and CLI commands can be added with minimal merge conflicts and clear module boundaries.

## Dependency Direction

```text
main.rs
  └─▶ cli (args, ui, conversation, repl, tui)
        └─▶ runtime (agent/{mod,loop_runner,retry,undo}, approval, context/{mod,budget,compact}, rpc, session)
              ├─▶ provider (mod, sse, openai, anthropic)
              ├─▶ tools (mod, fs/{read,write,edit,ls}, search, shell)
              └─▶ config (mod, presets, env, conventions)
                    └─▶ core (error, model, diff)
```

- **`src/core/`** — Provider-neutral data structures (`Message`, `ContentBlock`, `Usage`), flat `Error`/`Result`, and LCS diff / FNV-1a hashing utilities. No HTTP or terminal I/O.
- **`src/config/`** — Multi-source configuration loading (CLI > env > `.env` > `config.json` > defaults), provider presets (`openai`, `anthropic`, `mimo`, `deepseek`), and repository convention discovery (`AGENTS.md`, `.rpi/rules.md`, `.rpi/instructions.md`, `CLAUDE.md`).
- **`src/provider/`** — Wire adapters (`OpenAiProvider`, `AnthropicProvider`), shared WHATWG SSE parser, and retryable transport error classification.
- **`src/tools/`** — `Tool` trait, panic-safe `ToolRegistry`, and built-in filesystem (`read`, `write`, `edit`, `ls`), search (`grep`, `find`), and shell (`bash`) tools.
- **`src/runtime/`** — `Agent` synchronous turn loop, transient retry backoff, approval gating, `/undo` stack, 3-tier context governance, append-only JSONL session storage, and JSON-RPC 2.0 stdio server (`rpc.rs`, see `docs/rpc.md`).
- **`src/cli/`** — CLI argument parsing, the `Ui` trait, the `rustyline` REPL, and the full-screen Ratatui frontend. The interactive frontends share slash commands and transcript persistence.

## TUI execution

The TUI event loop owns terminal input, drawing, and the prompt draft. A worker owns the synchronous Agent, approval decisions, and transcript writes. The `Ui` adapter sends events to the renderer and waits for an explicit decision when a tool requires approval. Cancellation and terminal shutdown release that wait.

## Testing Pyramid

1. **Inline unit tests (`#[cfg(test)]`)** — White-box tests for pure logic, parsers, and private helpers.
2. **Integration tests (`tests/`)** — Cross-module contracts sharing `tests/common/`:
   - `tests/http_e2e.rs` — Loopback TCP wire-format tests for OpenAI & Anthropic.
   - `tests/agent_flow.rs` — Multi-step tool execution, retries, cancellation, and undo.
   - `tests/repl_commands.rs` — Non-TTY slash command execution against `Agent` and `Session`.
   - `tests/rpc.rs` — JSON-RPC 2.0 stdio server mode, streaming events, approvals, interrupts, history, updates, compaction, and undo.
3. **Binary verification (`scripts/verify/`)** — End-to-end smoke suite (`smoke.sh`), REPL Ctrl+C probe (`ctrlc_probe.py`), and full-screen TUI probe (`tui_probe.py`) against `mock_server.py`.
