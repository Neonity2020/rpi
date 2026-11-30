# ADR 0001: Synchronous Single-Crate Layered Architecture

## Status
Accepted

## Context
`rpi` is a ~12k-LOC terminal AI coding agent designed to remain small, readable, and dependency-light. As features grew (approval modes, undo stack, 3-tier context compaction, conventions, multi-provider SSE), flat files under `src/` began to bloat (`agent.rs` > 1,700 LOC, `interactive.rs` > 1,000 LOC).

## Decision
1. **Keep a single Cargo crate** (`rpi` lib + thin `rpi` bin) rather than splitting prematurely into a Cargo workspace.
2. **Organize `src/` into five explicit layers**: `core`, `config`, `provider`, `tools`, `runtime`, and `cli`.
3. **Preserve backward-compatible crate root re-exports** in `src/lib.rs` so external callers and integration tests remain decoupled from internal file moves.

## Consequences
- Fast compilation, single lockfile/release workflow, and zero cross-crate boilerplate.
- Clear boundaries allow future extraction into `crates/rpi-core` and `crates/rpi-cli` if additional frontends (e.g., daemon, TUI, MCP server) are introduced later.
