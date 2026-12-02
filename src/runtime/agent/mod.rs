//! The agent loop: provider call → tool execution → repeat.
//!
//! One `run_turn` consumes a user message and drives the model until it stops
//! requesting tools. Every assistant message and every tool result is appended
//! to the in-memory transcript, which is also what the caller persists.

mod loop_runner;
mod retry;
mod undo;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::approval::{self, ApprovalMode};
use crate::config::Config;
use crate::context::{self, ContextStats};
use crate::conventions::ConventionFile;
use crate::model::{Message, Usage};
use crate::provider::{Provider, ToolSpec};
use crate::tools::{ToolContext, ToolRegistry};

use undo::FileUndoEntry;

/// Model-facing knobs for one session.
#[derive(Clone, Debug)]
pub struct AgentSettings {
    pub model: String,
    pub system: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub context_window: u64,
    pub auto_compact: bool,
    pub conventions: Vec<ConventionFile>,
    pub approval: ApprovalMode,
    pub max_retries: usize,
    pub max_steps: usize,
}

impl AgentSettings {
    pub fn from_config(config: &Config, cwd: &std::path::Path) -> Self {
        let (system, conventions) = config.effective_system_prompt_with_conventions(cwd);
        AgentSettings {
            model: config.model.clone(),
            system,
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            context_window: config.effective_context_window(),
            auto_compact: config.auto_compact,
            conventions,
            approval: config.approval,
            max_retries: config.max_retries,
            max_steps: config.max_steps,
        }
    }
}

/// Summary of one context-compaction pass.
#[derive(Clone, Debug)]
pub struct CompactionReport {
    pub before_messages: usize,
    pub after_messages: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub pruned_tool_results: usize,
    pub used_llm_summary: bool,
}

/// Summary of one completed turn.
#[derive(Clone, Debug)]
pub struct TurnReport {
    /// Visible text accumulated across all provider calls in the turn.
    pub text: String,
    /// Provider round-trips used.
    pub steps: usize,
    /// Tool invocations executed.
    pub tool_calls: usize,
    /// Token usage for this turn only.
    pub usage: Usage,
    /// Wall-clock duration.
    pub elapsed: Duration,
    /// True when automatic context pruning or compaction rewrote pre-turn messages.
    pub compacted: bool,
}

/// Coordinator between provider, tools and transcript.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    settings: AgentSettings,
    ctx: ToolContext,
    messages: Vec<Message>,
    usage: Usage,
    last_input_tokens: Option<u64>,
    cancel: Arc<AtomicBool>,
    provider_busy: Arc<AtomicBool>,
    failed_turn_recorded: bool,
    always_allowed: HashSet<String>,
    undo_stack: Vec<FileUndoEntry>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        settings: AgentSettings,
        mut ctx: ToolContext,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        ctx.cancel = Arc::clone(&cancel);
        Agent {
            provider,
            tools,
            settings,
            ctx,
            messages: Vec::new(),
            usage: Usage::default(),
            last_input_tokens: None,
            cancel,
            provider_busy: Arc::default(),
            failed_turn_recorded: false,
            always_allowed: HashSet::new(),
            undo_stack: Vec::new(),
        }
    }

    pub(crate) fn set_provider_busy(&mut self, busy: Arc<AtomicBool>) {
        self.provider_busy = busy;
    }

    pub(crate) fn failed_turn_recorded(&self) -> bool {
        self.failed_turn_recorded
    }

    /// Shared flag the Ctrl+C handler flips to abort the in-flight request.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Ask the in-flight request (if any) to stop. Safe to call from a signal
    /// handler thread.
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Clear a previous cancellation request.
    pub fn reset_cancel(&self) {
        self.cancel.store(false, Ordering::SeqCst);
    }

    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        let model = model.into();
        if self.settings.model != model {
            self.settings.model = model;
            self.last_input_tokens = None;
        }
    }

    pub(crate) fn set_provider(&mut self, provider: Arc<dyn Provider>) {
        self.provider = provider;
        self.last_input_tokens = None;
    }

    pub fn set_context_window(&mut self, window: u64) {
        self.settings.context_window = window;
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.settings.approval
    }

    pub fn set_approval_mode(&mut self, mode: ApprovalMode) {
        self.settings.approval = mode;
        self.always_allowed.clear();
    }

    pub fn always_allowed_tools(&self) -> Vec<String> {
        let mut names: Vec<String> = self.always_allowed.iter().cloned().collect();
        names.sort();
        names
    }

    pub fn clear_always_allowed(&mut self) {
        self.always_allowed.clear();
    }

    pub fn system_prompt(&self) -> &str {
        &self.settings.system
    }

    pub fn tool_names(&self) -> Vec<&'static str> {
        let mut names = self.tools.names();
        if self.settings.approval == ApprovalMode::ReadOnly {
            names.retain(|name| !approval::is_mutating_tool(name));
        }
        names
    }

    pub(super) fn active_tool_specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.tools.specs();
        if self.settings.approval == ApprovalMode::ReadOnly {
            specs.retain(|spec| !approval::is_mutating_tool(&spec.name));
        }
        specs
    }

    /// Cumulative usage for the whole process.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Conversation so far, including tool results.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Rehydrate a previously persisted transcript (resume).
    pub fn set_messages(&mut self, messages: Vec<Message>) {
        self.messages = messages;
        self.last_input_tokens = None;
    }

    /// Drop everything after `len` messages (rollback after a failed turn).
    pub fn truncate_messages(&mut self, len: usize) {
        if len < self.messages.len() {
            self.messages.truncate(len);
            self.last_input_tokens = None;
        }
    }

    /// Drop the conversation and per-session approvals/undo state while keeping model config.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.usage = Usage::default();
        self.last_input_tokens = None;
        self.always_allowed.clear();
        self.undo_stack.clear();
    }

    /// Approximate size of the transcript in tokens (ASCII + CJK aware).
    pub fn estimated_tokens(&self) -> u64 {
        self.messages
            .iter()
            .map(context::estimate_message_tokens)
            .sum()
    }

    /// Snapshot of current context budget usage across system, tools, and transcript.
    pub fn context_stats(&self) -> ContextStats {
        let system_tokens = context::estimate_text_tokens(&self.settings.system);
        let tools_tokens = context::estimate_tools_tokens(&self.active_tool_specs());
        let messages_tokens = self.estimated_tokens();
        ContextStats {
            system_tokens,
            tools_tokens,
            messages_tokens,
            total_estimated_tokens: system_tokens + tools_tokens + messages_tokens,
            last_reported_input_tokens: self.last_input_tokens,
            context_window: self.settings.context_window,
            auto_compact: self.settings.auto_compact,
            message_count: self.messages.len(),
        }
    }

    /// Project convention files currently folded into the system prompt.
    pub fn conventions(&self) -> &[ConventionFile] {
        &self.settings.conventions
    }

    /// Re-scan project conventions from `cwd` and refresh the active system prompt.
    pub fn reload_conventions(
        &mut self,
        config: &Config,
        cwd: &std::path::Path,
    ) -> Vec<ConventionFile> {
        let (system, conventions) = config.effective_system_prompt_with_conventions(cwd);
        self.settings.system = system;
        self.settings.conventions = conventions.clone();
        conventions
    }
}

#[cfg(test)]
mod tests;
