//! `rpi` — a small, readable AI coding agent.
//!
//! Layers, bottom to top:
//! - [`core`]: provider-neutral messages, flat errors, and diff/hash primitives;
//! - [`config`]: multi-source configuration loading and project convention discovery;
//! - [`provider`]: one streaming HTTP call per provider turn;
//! - [`tools`]: filesystem, search, and shell capabilities the model can invoke;
//! - [`runtime`]: the provider ↔ tool loop, approval gating, context governance, and sessions;
//! - [`cli`]: CLI argument parsing, presentation, and the interactive REPL.
//!
//! The binary is intentionally thin; everything testable lives here.

pub mod cli;
pub mod config;
pub mod core;
pub mod provider;
pub mod runtime;
pub mod tools;

// Backward-compatible module re-exports so internal and external callers
// keep working across the layered reorganization.
pub use cli::{repl as interactive, ui};
pub use config::conventions;
pub use core::{diff, error, model};
pub use runtime::{agent, approval, context, session};

pub use agent::{Agent, AgentSettings, CompactionReport, TurnReport};
pub use approval::{ApprovalDecision, ApprovalMode, ApprovalRequest};
pub use config::Config;
pub use context::ContextStats;
pub use conventions::ConventionFile;
pub use error::{Error, Result};
pub use model::{ContentBlock, Message, Role, Usage};
pub use provider::{ChatRequest, Provider, StreamEvent, StreamOutcome, ToolSpec};
pub use session::{Session, SessionSummary};
pub use tools::{Tool, ToolContext, ToolOutcome, ToolRegistry};
pub use ui::{PlainUi, StreamUi, Style, Ui};
