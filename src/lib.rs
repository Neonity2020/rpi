//! `rpi` — a small, readable AI coding agent.
//!
//! Layers, bottom to top:
//! - [`model`]: provider-neutral messages and content blocks;
//! - [`provider`]: one streaming HTTP call per provider turn;
//! - [`tools`]: filesystem/shell capabilities the model can invoke;
//! - [`agent`]: the provider ↔ tool loop;
//! - [`session`]: append-only JSONL transcripts;
//! - [`ui`] / [`interactive`]: presentation and the REPL.
//!
//! The binary is intentionally thin; everything testable lives here.

pub mod agent;
pub mod config;
pub mod error;
pub mod interactive;
pub mod model;
pub mod provider;
pub mod session;
pub mod tools;
pub mod ui;

pub use agent::{Agent, AgentSettings, TurnReport};
pub use config::Config;
pub use error::{Error, Result};
pub use model::{ContentBlock, Message, Role, Usage};
pub use provider::{ChatRequest, Provider, StreamEvent, StreamOutcome, ToolSpec};
pub use session::Session;
pub use tools::{Tool, ToolContext, ToolOutcome, ToolRegistry};
pub use ui::{PlainUi, StreamUi, Style, Ui};
