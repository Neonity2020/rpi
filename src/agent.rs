//! The agent loop: provider call → tool execution → repeat.
//!
//! One `run_turn` consumes a user message and drives the model until it stops
//! requesting tools. Every assistant message and every tool result is appended
//! to the in-memory transcript, which is also what the caller persists.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::approval::{self, ApprovalDecision, ApprovalMode, ApprovalRequest};
use crate::config::Config;
use crate::context::{self, ContextStats};
use crate::conventions::ConventionFile;
use crate::diff::fnv1a_64;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, Message, Usage};
use crate::provider::{ChatRequest, Provider, StreamEvent, StreamOutcome, ToolSpec};
use crate::tools::{ToolContext, ToolOutcome, ToolRegistry};
use crate::ui::{Ui, format_duration, preview_args};

const MAX_UNDO_ENTRIES: usize = 50;
const MAX_UNDO_BYTES: usize = 4 * 1024 * 1024;

/// Model-facing knobs for one session.
#[derive(Clone, Debug)]
pub struct AgentSettings {
    pub model: String,
    pub system: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub max_steps: usize,
    pub context_window: u64,
    pub auto_compact: bool,
    pub conventions: Vec<ConventionFile>,
    pub approval: ApprovalMode,
    pub max_retries: usize,
}

impl AgentSettings {
    pub fn from_config(config: &Config, cwd: &std::path::Path) -> Self {
        let (system, conventions) = config.effective_system_prompt_with_conventions(cwd);
        AgentSettings {
            model: config.model.clone(),
            system,
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            max_steps: config.max_steps,
            context_window: config.effective_context_window(),
            auto_compact: config.auto_compact,
            conventions,
            approval: config.approval,
            max_retries: config.max_retries,
        }
    }
}

struct FileUndoEntry {
    path: PathBuf,
    display: String,
    before: Option<Vec<u8>>,
    after_hash: u64,
    after_len: u64,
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
            always_allowed: HashSet::new(),
            undo_stack: Vec::new(),
        }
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
        self.settings.model = model.into();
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

    pub fn undo_count(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
    }

    pub fn clear_always_allowed(&mut self) {
        self.always_allowed.clear();
    }

    /// Revert the most recent `write` or `edit` made during this session,
    /// refusing to overwrite files modified externally since the tool ran.
    pub fn undo_last_edit(&mut self) -> Result<String> {
        self.undo_last_edit_with(false)
    }

    /// Revert the most recent `write` or `edit`, optionally bypassing external-edit checks.
    pub fn undo_last_edit_with(&mut self, force: bool) -> Result<String> {
        let Some(entry) = self.undo_stack.pop() else {
            return Err(Error::Tool("nothing to undo in this session".to_string()));
        };
        if !force {
            let matches_expected = crate::diff::hash_file(&entry.path).ok()
                == Some((entry.after_hash, entry.after_len));
            if !matches_expected {
                let display = entry.display.clone();
                self.undo_stack.push(entry);
                return Err(Error::Tool(format!(
                    "cannot undo {display}: file was modified externally (use `/undo --force` to overwrite or `/undo drop` to skip)"
                )));
            }
        }
        match &entry.before {
            Some(previous) => {
                if let Err(e) = std::fs::write(&entry.path, previous) {
                    self.undo_stack.push(entry);
                    return Err(e.into());
                }
                Ok(format!(
                    "reverted {} ({} bytes restored)",
                    entry.display,
                    previous.len()
                ))
            }
            None => match std::fs::remove_file(&entry.path) {
                Ok(()) => Ok(format!("removed newly created {}", entry.display)),
                Err(e) if force && e.kind() == std::io::ErrorKind::NotFound => Ok(format!(
                    "already absent; cleared undo entry for {}",
                    entry.display
                )),
                Err(e) => {
                    self.undo_stack.push(entry);
                    Err(e.into())
                }
            },
        }
    }

    /// Discard the top entry from the `/undo` stack without touching disk.
    pub fn drop_last_undo(&mut self) -> Result<String> {
        let Some(entry) = self.undo_stack.pop() else {
            return Err(Error::Tool("nothing to undo in this session".to_string()));
        };
        Ok(format!("dropped undo entry for {}", entry.display))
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

    fn active_tool_specs(&self) -> Vec<ToolSpec> {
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

    /// Condense earlier turns via LLM summarization (or prune old tool outputs if
    /// there is only one turn so far). Returns `Ok(None)` when nothing can be compacted.
    pub fn compact(
        &mut self,
        focus: Option<&str>,
        _ui: &mut dyn Ui,
    ) -> Result<Option<CompactionReport>> {
        self.cancel.store(false, Ordering::SeqCst);
        let before_messages = self.messages.len();
        let before_tokens = self.context_stats().effective_tokens();
        let keep_recent_tokens = (self.settings.context_window / 4).clamp(2_000, 24_000);

        let initial_goal = context::extract_initial_goal(&self.messages);

        if let Some(split) = context::find_safe_split(&self.messages, keep_recent_tokens) {
            let prefix = self.messages[..split].to_vec();
            let (summary, used_llm_summary) = match self.summarize_prefix(&prefix, focus) {
                Ok(summary) => (summary, true),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(_) => (context::build_fallback_summary(&prefix), false),
            };
            self.messages = context::build_compacted_messages(
                &summary,
                &self.messages[split..],
                initial_goal.as_deref(),
            );
            self.last_input_tokens = None;
            let after_tokens = self.context_stats().effective_tokens();
            return Ok(Some(CompactionReport {
                before_messages,
                after_messages: self.messages.len(),
                before_tokens,
                after_tokens,
                pruned_tool_results: 0,
                used_llm_summary,
            }));
        }

        let pruned = context::prune_old_tool_results(
            &mut self.messages,
            2,
            context::PRUNE_MIN_TOOL_RESULT_BYTES,
        );
        if pruned == 0 {
            return Ok(None);
        }
        self.last_input_tokens = None;
        let after_tokens = self.context_stats().effective_tokens();
        Ok(Some(CompactionReport {
            before_messages,
            after_messages: self.messages.len(),
            before_tokens,
            after_tokens,
            pruned_tool_results: pruned,
            used_llm_summary: false,
        }))
    }

    /// Run one user turn to completion.
    ///
    /// If the request is cancelled (Ctrl+C) the transcript is rolled back to
    /// where it was before the turn, so the next request never carries a
    /// dangling `tool_use` without its result.
    pub fn run_turn(&mut self, input: &str, ui: &mut dyn Ui) -> Result<TurnReport> {
        if input.trim().is_empty() {
            return Err(Error::Provider("prompt is empty".to_string()));
        }
        let turn_start = self.messages.len();
        let mut pre_turn_backup: Option<Vec<Message>> = None;
        let mut compacted = false;
        let mut auto_compacted_llm = false;
        self.cancel.store(false, Ordering::SeqCst);
        let started = Instant::now();
        let usage_before = self.usage;
        self.messages.push(Message::user(input));

        let specs = self.active_tool_specs();
        let mut transcript = String::new();
        let mut steps = 0usize;
        let mut tool_calls = 0usize;

        loop {
            if steps >= self.settings.max_steps {
                self.rollback_turn(pre_turn_backup, turn_start);
                return Err(Error::Provider(format!(
                    "gave up after {} provider round-trips without a final answer",
                    self.settings.max_steps
                )));
            }
            if self.settings.auto_compact
                && let Err(error) = self.govern_context(
                    ui,
                    &mut pre_turn_backup,
                    &mut compacted,
                    &mut auto_compacted_llm,
                    turn_start,
                )
            {
                self.rollback_turn(pre_turn_backup, turn_start);
                return Err(error);
            }
            steps += 1;

            let request = OwnedRequest {
                model: self.settings.model.clone(),
                system: self.settings.system.clone(),
                messages: self.messages.clone(),
                tools: specs.clone(),
                max_tokens: self.settings.max_tokens,
                temperature: self.settings.temperature,
            };
            let outcome = match self.call_provider(request, ui, &mut transcript) {
                Ok(outcome) => outcome,
                Err(error) => {
                    ui.on_assistant_end();
                    self.rollback_turn(pre_turn_backup, turn_start);
                    return Err(error);
                }
            };
            ui.on_assistant_end();
            self.usage.add(outcome.usage);
            if outcome.usage.input_tokens > 0 {
                self.last_input_tokens = Some(outcome.usage.input_tokens);
            }

            let calls: Vec<(String, String, Value)> = outcome
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();
            self.messages.push(Message::assistant(outcome.blocks));

            if calls.is_empty() {
                return Ok(TurnReport {
                    text: transcript,
                    steps,
                    tool_calls,
                    usage: Usage {
                        input_tokens: self
                            .usage
                            .input_tokens
                            .saturating_sub(usage_before.input_tokens),
                        output_tokens: self
                            .usage
                            .output_tokens
                            .saturating_sub(usage_before.output_tokens),
                    },
                    elapsed: started.elapsed(),
                    compacted,
                });
            }

            let mut results = Vec::with_capacity(calls.len());
            for (id, name, input) in calls {
                if self.cancel.load(Ordering::SeqCst) {
                    self.rollback_turn(pre_turn_backup, turn_start);
                    return Err(Error::Cancelled);
                }
                tool_calls += 1;
                ui.on_tool_start(&name, &input);
                let tool_started = Instant::now();
                let result = self.execute_tool(&name, &input, ui);
                if self.cancel.load(Ordering::SeqCst) {
                    self.rollback_turn(pre_turn_backup, turn_start);
                    return Err(Error::Cancelled);
                }
                ui.on_tool_result(&name, &result, tool_started.elapsed());
                results.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: result.content,
                    is_error: result.is_error,
                });
            }
            self.messages.push(Message::tool_results(results));
        }
    }

    fn execute_tool(&mut self, name: &str, input: &Value, ui: &mut dyn Ui) -> ToolOutcome {
        if approval::is_mutating_tool(name) {
            match self.settings.approval {
                ApprovalMode::ReadOnly => {
                    return ToolOutcome::err(format!(
                        "tool '{name}' is disabled in read-only mode"
                    ));
                }
                ApprovalMode::Ask => {
                    let (warnings, high_risk) = approval::assess_risk(name, input, &self.ctx.cwd);
                    if high_risk || !self.always_allowed.contains(name) {
                        let diff = approval::preview_tool_diff(name, input, &self.ctx);
                        let request = ApprovalRequest {
                            tool: name.to_string(),
                            summary: preview_args(input),
                            diff,
                            warnings,
                            high_risk,
                        };
                        match ui.confirm_tool(&request) {
                            ApprovalDecision::AllowOnce => {}
                            ApprovalDecision::AllowToolForSession => {
                                if !high_risk {
                                    self.always_allowed.insert(name.to_string());
                                }
                            }
                            ApprovalDecision::Deny(reason) => {
                                let detail = reason.unwrap_or_else(|| {
                                    format!("user denied execution of '{name}'")
                                });
                                return ToolOutcome::err(detail);
                            }
                            ApprovalDecision::Cancel => {
                                self.cancel.store(true, Ordering::SeqCst);
                                return ToolOutcome::err("interrupted by user");
                            }
                        }
                    }
                }
                ApprovalMode::Auto => {}
            }
        }

        let undo_prep = if matches!(name, "write" | "edit") {
            self.prepare_undo(input)
        } else {
            None
        };

        let outcome = self.tools.run(name, input, &self.ctx);
        if !outcome.is_error
            && let Some((path, display, before)) = undo_prep
        {
            self.push_undo(path, display, before);
        }
        outcome
    }

    fn prepare_undo(&self, input: &Value) -> Option<(PathBuf, String, Option<Vec<u8>>)> {
        let raw_path = input.get("path").and_then(Value::as_str)?;
        let path = self.ctx.resolve(raw_path);
        let display = self.ctx.display(&path);
        if !path.exists() {
            return Some((path, display, None));
        }
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() as usize > MAX_UNDO_BYTES {
            return None;
        }
        let before = std::fs::read(&path).ok()?;
        Some((path, display, Some(before)))
    }

    fn push_undo(&mut self, path: PathBuf, display: String, before: Option<Vec<u8>>) {
        let Ok((after_hash, after_len)) = crate::diff::hash_file(&path) else {
            return;
        };
        if let Some(prev) = before.as_deref()
            && prev.len() as u64 == after_len
            && fnv1a_64(prev) == after_hash
        {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO_ENTRIES {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(FileUndoEntry {
            path,
            display,
            before,
            after_hash,
            after_len,
        });
    }

    fn rollback_turn(&mut self, backup: Option<Vec<Message>>, turn_start: usize) {
        if let Some(saved) = backup {
            self.messages = saved;
        } else {
            self.messages.truncate(turn_start);
        }
        self.last_input_tokens = None;
    }

    fn govern_context(
        &mut self,
        ui: &mut dyn Ui,
        pre_turn_backup: &mut Option<Vec<Message>>,
        compacted: &mut bool,
        auto_compacted_llm: &mut bool,
        turn_start: usize,
    ) -> Result<()> {
        let threshold =
            context::auto_compact_threshold(self.settings.context_window, self.settings.max_tokens);
        if self.context_stats().effective_tokens() < threshold {
            return Ok(());
        }

        if pre_turn_backup.is_none() {
            *pre_turn_backup = Some(self.messages[..turn_start].to_vec());
        }

        let pruned = context::prune_old_tool_results(
            &mut self.messages,
            context::PRUNE_KEEP_RECENT_MESSAGES,
            context::PRUNE_MIN_TOOL_RESULT_BYTES,
        );
        if pruned > 0 {
            self.last_input_tokens = None;
            *compacted = true;
            ui.on_notice(&format!(
                "context: pruned {pruned} old tool result{} (~{} tokens now)",
                if pruned == 1 { "" } else { "s" },
                self.context_stats().effective_tokens()
            ));
        }

        if !*auto_compacted_llm && self.context_stats().effective_tokens() >= threshold {
            *auto_compacted_llm = true;
            let keep_recent_tokens = (self.settings.context_window / 4).clamp(2_000, 24_000);
            if let Some(split) = context::find_safe_split(&self.messages, keep_recent_tokens) {
                let before_count = self.messages.len();
                let initial_goal = context::extract_initial_goal(&self.messages);
                let prefix = self.messages[..split].to_vec();
                let summary = match self.summarize_prefix(&prefix, None) {
                    Ok(summary) => summary,
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(_) => context::build_fallback_summary(&prefix),
                };
                self.messages = context::build_compacted_messages(
                    &summary,
                    &self.messages[split..],
                    initial_goal.as_deref(),
                );
                self.last_input_tokens = None;
                *compacted = true;
                ui.on_notice(&format!(
                    "context: compacted {before_count} -> {} messages (~{} tokens now)",
                    self.messages.len(),
                    self.context_stats().effective_tokens()
                ));
            }
        }

        // Tier-3 safety net: if still near the hard context ceiling, drop oldest
        // complete turn units deterministically while keeping the current turn.
        let hard_limit = self.settings.context_window * 95 / 100;
        let stats_now = self.context_stats();
        if stats_now.effective_tokens() >= hard_limit {
            let fixed = stats_now.system_tokens + stats_now.tools_tokens;
            let target_msgs = hard_limit.saturating_sub(fixed).max(1_024);
            if let Some((compacted_msgs, dropped)) =
                context::drop_oldest_turns(&self.messages, target_msgs, 1)
            {
                self.messages = compacted_msgs;
                self.last_input_tokens = None;
                *compacted = true;
                ui.on_notice(&format!(
                    "context: dropped {dropped} oldest turn(s) to fit hard window limit (~{} tokens now)",
                    self.context_stats().effective_tokens()
                ));
            }
        }
        Ok(())
    }

    fn summarize_prefix(&mut self, prefix: &[Message], focus: Option<&str>) -> Result<String> {
        let prompt = context::build_compaction_prompt(prefix, focus);
        let request = OwnedRequest {
            model: self.settings.model.clone(),
            system: "You are summarizing an earlier coding session concisely and accurately."
                .to_string(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            max_tokens: self.settings.max_tokens.min(2048),
            temperature: 0.1,
        };
        let mut discard_ui = DiscardUi;
        let mut text = String::new();
        let outcome = self.call_provider(request, &mut discard_ui, &mut text)?;
        self.usage.add(outcome.usage);
        let summary = if text.trim().is_empty() {
            outcome
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        } else {
            text
        };
        if summary.trim().is_empty() {
            return Err(Error::Provider(
                "compaction returned an empty summary".to_string(),
            ));
        }
        Ok(summary)
    }

    /// Run one provider call on a worker thread so Ctrl+C can interrupt it,
    /// retrying transient HTTP/transport failures before any output is emitted.
    fn call_provider(
        &self,
        request: OwnedRequest,
        ui: &mut dyn Ui,
        transcript: &mut String,
    ) -> Result<StreamOutcome> {
        let mut attempt = 0usize;
        loop {
            let mut emitted_any = false;
            match self.call_provider_once(&request, ui, transcript, &mut emitted_any) {
                Ok(outcome) => return Ok(outcome),
                Err(Error::TransientHttp {
                    message,
                    retry_after,
                }) if !emitted_any && attempt < self.settings.max_retries => {
                    attempt += 1;
                    let delay = retry_after
                        .unwrap_or_else(|| Duration::from_millis(500 * (1u64 << (attempt - 1))))
                        .min(Duration::from_secs(30));
                    ui.on_notice(&format!(
                        "provider error ({message}); retrying ({attempt}/{}) in {}…",
                        self.settings.max_retries,
                        format_duration(delay)
                    ));
                    self.sleep_cancelable(delay)?;
                }
                Err(Error::TransientHttp { message, .. }) => return Err(Error::Http(message)),
                Err(other) => return Err(other),
            }
        }
    }

    fn call_provider_once(
        &self,
        request: &OwnedRequest,
        ui: &mut dyn Ui,
        transcript: &mut String,
        emitted_any: &mut bool,
    ) -> Result<StreamOutcome> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let provider = Arc::clone(&self.provider);
        let cancelled = Arc::clone(&self.cancel);
        let (sender, receiver) = mpsc::sync_channel::<WorkerMessage>(128);
        let owned = OwnedRequest {
            model: request.model.clone(),
            system: request.system.clone(),
            messages: request.messages.clone(),
            tools: request.tools.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
        };

        std::thread::Builder::new()
            .name("rpi-provider".to_string())
            .spawn(move || {
                let chat = ChatRequest {
                    model: &owned.model,
                    system: &owned.system,
                    messages: &owned.messages,
                    tools: &owned.tools,
                    max_tokens: owned.max_tokens,
                    temperature: owned.temperature,
                };
                let mut sink = |event: StreamEvent| {
                    if cancelled.load(Ordering::SeqCst) {
                        return false;
                    }
                    sender.send(WorkerMessage::Event(event)).is_ok()
                };
                let outcome = provider.stream(&chat, &mut sink);
                let _ = sender.send(WorkerMessage::Finished(outcome));
            })
            .map_err(|e| Error::Provider(format!("cannot start provider worker: {e}")))?;

        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(WorkerMessage::Event(event)) => {
                    if matches!(event, StreamEvent::Text(_) | StreamEvent::Thinking(_)) {
                        *emitted_any = true;
                    }
                    dispatch_event(ui, transcript, event);
                }
                Ok(WorkerMessage::Finished(outcome)) => return outcome,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Provider(
                        "provider worker exited without returning a result".to_string(),
                    ));
                }
            }
        }
    }

    fn sleep_cancelable(&self, duration: Duration) -> Result<()> {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
}

/// A provider request owned end-to-end, so it can move to a worker thread.
struct OwnedRequest {
    model: String,
    system: String,
    messages: Vec<Message>,
    tools: Vec<ToolSpec>,
    max_tokens: u32,
    temperature: f64,
}

enum WorkerMessage {
    Event(StreamEvent),
    Finished(Result<StreamOutcome>),
}

struct DiscardUi;

impl Ui for DiscardUi {}

fn dispatch_event(ui: &mut dyn Ui, transcript: &mut String, event: StreamEvent) {
    match event {
        StreamEvent::Text(text) => {
            ui.on_text(&text);
            transcript.push_str(&text);
        }
        StreamEvent::Thinking(text) => ui.on_thinking(&text),
        StreamEvent::ToolUseStart { .. } | StreamEvent::ToolUseArgs { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::temp_workspace;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Provider that replays a fixed script of outcomes.
    struct ScriptedProvider {
        script: Mutex<VecDeque<Vec<ContentBlock>>>,
        requests: Mutex<Vec<Vec<Message>>>,
    }

    impl ScriptedProvider {
        fn new(script: Vec<Vec<ContentBlock>>) -> Self {
            ScriptedProvider {
                script: Mutex::new(script.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        fn stream(
            &self,
            request: &ChatRequest<'_>,
            sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<crate::provider::StreamOutcome> {
            self.requests
                .lock()
                .unwrap()
                .push(request.messages.to_vec());
            let blocks = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| Error::Provider("script exhausted".to_string()))?;
            for block in &blocks {
                if let ContentBlock::Text { text } = block
                    && !sink(StreamEvent::Text(text.clone()))
                {
                    return Err(Error::Cancelled);
                }
            }
            Ok(crate::provider::StreamOutcome {
                blocks,
                stop_reason: "stop".to_string(),
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                },
            })
        }
    }

    fn settings() -> AgentSettings {
        AgentSettings {
            model: "test-model".to_string(),
            system: "you are a test".to_string(),
            max_tokens: 100,
            temperature: 0.0,
            max_steps: 8,
            context_window: 128_000,
            auto_compact: true,
            conventions: Vec::new(),
            approval: ApprovalMode::Auto,
            max_retries: 2,
        }
    }

    #[test]
    fn executes_tool_calls_then_answers() {
        let ws = temp_workspace("agent-loop");
        std::fs::write(ws.path().join("a.txt"), "content\n").unwrap();
        let provider = ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "a.txt"}),
            }],
            vec![ContentBlock::text("the file says content")],
        ]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );

        let report = agent
            .run_turn(
                "what is in a.txt?",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();
        assert_eq!(report.steps, 2);
        assert_eq!(report.tool_calls, 1);
        assert!(report.text.contains("the file says content"));
        assert_eq!(report.usage.input_tokens, 20);

        // user, assistant(tool_use), user(tool_result), assistant(text)
        let messages = agent.messages();
        assert_eq!(messages.len(), 4);
        match &messages[2].blocks[0] {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_use_id, "c1");
                assert!(content.contains("content"));
                assert!(!is_error);
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn stops_when_the_model_answers_directly() {
        let ws = temp_workspace("agent-direct");
        let provider = ScriptedProvider::new(vec![vec![ContentBlock::text("hello!")]]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let report = agent
            .run_turn(
                "hi",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();
        assert_eq!(report.steps, 1);
        assert_eq!(agent.messages().len(), 2);
    }

    #[test]
    fn max_steps_is_enforced() {
        let ws = temp_workspace("agent-maxsteps");
        let looping: Vec<Vec<ContentBlock>> = (0..20)
            .map(|index| {
                vec![ContentBlock::ToolUse {
                    id: format!("c{index}"),
                    name: "ls".into(),
                    input: json!({}),
                }]
            })
            .collect();
        let mut settings = settings();
        settings.max_steps = 3;
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(looping)),
            ToolRegistry::builtin(false),
            settings,
            ToolContext::new(ws.path(), false),
        );
        let err = agent
            .run_turn(
                "loop",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("gave up after 3"), "{err}");
    }

    /// Emits text forever until the consumer stops asking for more.
    struct EndlessProvider;

    impl Provider for EndlessProvider {
        fn name(&self) -> &str {
            "endless"
        }

        fn stream(
            &self,
            _request: &ChatRequest<'_>,
            sink: &mut dyn FnMut(StreamEvent) -> bool,
        ) -> Result<crate::provider::StreamOutcome> {
            loop {
                if !sink(StreamEvent::Text("tick".to_string())) {
                    return Err(Error::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Discards every UI event.
    struct QuietUi;

    impl Ui for QuietUi {}

    #[test]
    fn ctrl_c_cancels_the_turn_and_rolls_back_the_transcript() {
        let ws = temp_workspace("agent-cancel");
        let mut agent = Agent::new(
            Arc::new(EndlessProvider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let cancel = agent.cancel_handle();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::SeqCst);
        });

        let error = agent.run_turn("never finishes", &mut QuietUi).unwrap_err();
        canceller.join().unwrap();

        assert!(matches!(error, Error::Cancelled), "{error}");
        assert!(
            agent.messages().is_empty(),
            "a cancelled turn must not leave a dangling user message"
        );
        assert_eq!(agent.usage().total(), 0);
    }

    #[test]
    fn provider_errors_also_roll_back_the_turn() {
        let ws = temp_workspace("agent-error-rollback");
        // Empty script: the first request fails with "script exhausted".
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![])),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let error = agent.run_turn("hi", &mut QuietUi).unwrap_err();
        assert!(error.to_string().contains("script exhausted"), "{error}");
        assert!(agent.messages().is_empty());
    }

    #[test]
    fn cancel_flag_is_cleared_at_the_start_of_each_turn() {
        let ws = temp_workspace("agent-cancel-reset");
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![vec![ContentBlock::text("ok")]])),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent.request_cancel();
        let report = agent.run_turn("hi", &mut QuietUi).unwrap();
        assert_eq!(report.steps, 1);
        assert_eq!(agent.messages().len(), 2);
    }

    #[test]
    fn empty_prompt_is_rejected_before_any_request() {
        let ws = temp_workspace("agent-empty");
        let provider = ScriptedProvider::new(vec![]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let err = agent
            .run_turn(
                "   ",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "{err}");
        assert!(agent.messages().is_empty());
    }

    #[test]
    fn provider_receives_growing_transcript() {
        let ws = temp_workspace("agent-transcript");
        let provider = ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "ls".into(),
                input: json!({}),
            }],
            vec![ContentBlock::text("done")],
        ]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent
            .run_turn(
                "go",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();

        // The second request must already contain the tool result.
        let provider = ScriptedProvider::new(vec![vec![ContentBlock::text("done")]]);
        let mut fresh = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        fresh.set_messages(agent.messages().to_vec());
        let report = fresh
            .run_turn(
                "again",
                &mut crate::ui::PlainUi::new(crate::ui::Style::plain()),
            )
            .unwrap();
        assert_eq!(report.steps, 1);
        // 4 rehydrated messages + the new user turn + the final answer.
        assert_eq!(fresh.messages().len(), 6);
    }

    #[test]
    fn manual_compact_summarizes_earlier_turns_and_preserves_recent_turn() {
        let ws = temp_workspace("agent-compact");
        let provider = ScriptedProvider::new(vec![vec![ContentBlock::text(
            "Goal: inspect a.txt and continue with b.txt.",
        )]]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent.set_messages(vec![
            Message::user("first turn"),
            Message::assistant(vec![ContentBlock::text("first reply")]),
            Message::user("recent turn"),
            Message::assistant(vec![ContentBlock::text("recent reply")]),
        ]);

        let report = agent
            .compact(Some("b.txt"), &mut QuietUi)
            .unwrap()
            .expect("compaction report");
        assert!(report.used_llm_summary);
        assert_eq!(report.before_messages, 4);
        assert_eq!(report.after_messages, 4);
        assert!(agent.messages()[0].text().contains("inspect a.txt"));
        assert_eq!(agent.messages()[2].text(), "recent turn");
        assert_eq!(agent.messages()[3].text(), "recent reply");
    }

    #[test]
    fn auto_governance_prunes_old_tool_results_and_compacts_when_over_budget() {
        let ws = temp_workspace("agent-autogov");
        let mut cfg = settings();
        cfg.context_window = 4096;
        cfg.max_tokens = 256;

        // Response 1: compaction summary; Response 2: final answer for the new turn.
        let provider = ScriptedProvider::new(vec![
            vec![ContentBlock::text("Condensed earlier work.")],
            vec![ContentBlock::text("all done")],
        ]);
        let mut agent = Agent::new(
            Arc::new(provider),
            ToolRegistry::builtin(false),
            cfg,
            ToolContext::new(ws.path(), false),
        );

        let huge_output = "line of output\n".repeat(900); // ~13.5KB -> > 3000 tokens
        agent.set_messages(vec![
            Message::user("step 1"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "t1".into(),
                name: "read".into(),
                input: json!({"path": "big.txt"}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: huge_output,
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::text("read big.txt")]),
            Message::user("step 2"),
            Message::assistant(vec![ContentBlock::text("ok 2")]),
        ]);

        let report = agent.run_turn("final question", &mut QuietUi).unwrap();
        assert!(report.compacted);
        assert!(report.text.contains("all done"));
        assert!(
            agent.messages()[0]
                .text()
                .contains("Condensed earlier work")
        );
    }

    #[test]
    fn cancelled_turn_after_auto_compact_restores_original_messages() {
        let ws = temp_workspace("agent-gov-cancel");
        let mut cfg = settings();
        cfg.context_window = 4096;
        cfg.max_tokens = 256;

        // First call (auto-compaction summary) succeeds, second call (endless) cancels.
        struct CompactThenEndless {
            calls: Mutex<usize>,
        }
        impl Provider for CompactThenEndless {
            fn name(&self) -> &str {
                "compact-then-endless"
            }
            fn stream(
                &self,
                _request: &ChatRequest<'_>,
                sink: &mut dyn FnMut(StreamEvent) -> bool,
            ) -> Result<StreamOutcome> {
                let mut count = self.calls.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    return Ok(StreamOutcome {
                        blocks: vec![ContentBlock::text("summary")],
                        stop_reason: "stop".into(),
                        usage: Usage::default(),
                    });
                }
                loop {
                    if !sink(StreamEvent::Text("tick".into())) {
                        return Err(Error::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }

        let mut agent = Agent::new(
            Arc::new(CompactThenEndless {
                calls: Mutex::new(0),
            }),
            ToolRegistry::builtin(false),
            cfg,
            ToolContext::new(ws.path(), false),
        );
        let original = vec![
            Message::user("old turn"),
            Message::assistant(vec![ContentBlock::text("word ".repeat(3500))]),
            Message::user("second turn"),
            Message::assistant(vec![ContentBlock::text("reply 2")]),
        ];
        agent.set_messages(original.clone());

        let cancel = agent.cancel_handle();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel.store(true, Ordering::SeqCst);
        });
        let err = agent.run_turn("new turn", &mut QuietUi).unwrap_err();
        canceller.join().unwrap();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert_eq!(agent.messages(), original.as_slice());
    }

    #[test]
    fn manual_compact_degrades_to_deterministic_summary_when_provider_fails() {
        let ws = temp_workspace("agent-compact-fallback");
        // Empty script causes the summarizer call to return an error.
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![])),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent.set_messages(vec![
            Message::user("fix parser bug"),
            Message::assistant(vec![ContentBlock::text("checked parser.rs")]),
            Message::user("recent turn"),
            Message::assistant(vec![ContentBlock::text("recent reply")]),
        ]);

        let report = agent
            .compact(None, &mut QuietUi)
            .unwrap()
            .expect("fallback compaction");
        assert!(!report.used_llm_summary);
        assert_eq!(report.pruned_tool_results, 0);
        assert!(
            agent.messages()[0]
                .text()
                .contains("Original user goal: fix parser bug")
        );
        assert!(agent.messages()[0].text().contains("checked parser.rs"));
        assert_eq!(agent.messages()[2].text(), "recent turn");
    }

    #[test]
    fn auto_compact_runs_at_most_once_per_turn() {
        let ws = temp_workspace("agent-compact-once");
        let mut cfg = settings();
        cfg.context_window = 4096;
        cfg.max_tokens = 256;

        // If auto-compact triggered twice in one turn, this 3-entry script would
        // be exhausted or record two summary calls instead of one.
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ContentBlock::text("summary 1")],
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "ls".into(),
                input: json!({}),
            }],
            vec![ContentBlock::text("final answer")],
        ]));
        let mut agent = Agent::new(
            provider.clone(),
            ToolRegistry::builtin(false),
            cfg,
            ToolContext::new(ws.path(), false),
        );
        agent.set_messages(vec![
            Message::user("initial goal"),
            Message::assistant(vec![ContentBlock::text("word ".repeat(3500))]),
            Message::user("second turn"),
            Message::assistant(vec![ContentBlock::text("ok")]),
        ]);

        let report = agent
            .run_turn("run tool then answer", &mut QuietUi)
            .unwrap();
        assert!(report.compacted);
        assert_eq!(report.text, "final answer");
        // Exactly 3 provider calls: 1 summary + 1 tool step + 1 final step.
        assert_eq!(provider.requests.lock().unwrap().len(), 3);
    }

    #[test]
    fn read_only_mode_omits_and_blocks_mutating_tools() {
        let ws = temp_workspace("agent-ro");
        let mut cfg = settings();
        cfg.approval = ApprovalMode::ReadOnly;

        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "write".into(),
                input: json!({"path": "x.txt", "content": "nope"}),
            }],
            vec![ContentBlock::text("stopped")],
        ]));
        let mut agent = Agent::new(
            provider,
            ToolRegistry::builtin(true),
            cfg,
            ToolContext::new(ws.path(), true),
        );
        assert!(!agent.tool_names().contains(&"write"));
        assert!(!agent.tool_names().contains(&"edit"));
        assert!(!agent.tool_names().contains(&"bash"));

        agent.run_turn("write x.txt", &mut QuietUi).unwrap();
        assert!(!ws.path().join("x.txt").exists());
        match &agent.messages()[2].blocks[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(*is_error);
                assert!(content.contains("read-only mode"), "{content}");
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn ask_mode_respects_allow_deny_always_and_forces_high_risk_reconfirm() {
        use std::collections::VecDeque;

        struct ScriptedConfirmUi {
            decisions: VecDeque<ApprovalDecision>,
            seen_requests: Vec<ApprovalRequest>,
        }
        impl Ui for ScriptedConfirmUi {
            fn confirm_tool(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
                self.seen_requests.push(request.clone());
                self.decisions
                    .pop_front()
                    .unwrap_or(ApprovalDecision::Deny(None))
            }
        }

        let ws = temp_workspace("agent-ask");
        let mut cfg = settings();
        cfg.approval = ApprovalMode::Ask;
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "write".into(),
                input: json!({"path": "a.txt", "content": "one"}),
            }],
            vec![ContentBlock::ToolUse {
                id: "c2".into(),
                name: "write".into(),
                input: json!({"path": "b.txt", "content": "two"}),
            }],
            vec![ContentBlock::ToolUse {
                id: "c3".into(),
                name: "write".into(),
                input: json!({"path": "../outside.txt", "content": "bad"}),
            }],
            vec![ContentBlock::text("done")],
        ]));
        let mut agent = Agent::new(
            provider,
            ToolRegistry::builtin(false),
            cfg,
            ToolContext::new(ws.path(), false),
        );
        let mut ui = ScriptedConfirmUi {
            decisions: VecDeque::from([
                ApprovalDecision::AllowToolForSession,
                ApprovalDecision::Deny(None),
            ]),
            seen_requests: Vec::new(),
        };

        agent.run_turn("write files", &mut ui).unwrap();
        assert!(ws.path().join("a.txt").exists());
        assert!(ws.path().join("b.txt").exists());
        assert!(!ws.path().parent().unwrap().join("outside.txt").exists());
        // c2 skipped confirm because of AllowToolForSession; c3 forced confirm due to high_risk.
        assert_eq!(ui.seen_requests.len(), 2);
        assert!(!ui.seen_requests[0].high_risk);
        assert!(ui.seen_requests[1].high_risk);
    }

    #[test]
    fn undo_reverts_write_and_edit_and_rejects_external_modification() {
        let ws = temp_workspace("agent-undo");
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "write".into(),
                input: json!({"path": "u.txt", "content": "v1\n"}),
            }],
            vec![ContentBlock::ToolUse {
                id: "c2".into(),
                name: "edit".into(),
                input: json!({"path": "u.txt", "old_string": "v1", "new_string": "v2"}),
            }],
            vec![ContentBlock::text("done")],
        ]));
        let mut agent = Agent::new(
            provider,
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        agent
            .run_turn("create and edit u.txt", &mut QuietUi)
            .unwrap();
        assert_eq!(agent.undo_count(), 2);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("u.txt")).unwrap(),
            "v2\n"
        );

        // External edit must block /undo.
        std::fs::write(ws.path().join("u.txt"), "external\n").unwrap();
        let err = agent.undo_last_edit().unwrap_err().to_string();
        assert!(err.contains("modified externally"), "{err}");

        // Restore expected content so both undo steps succeed cleanly.
        std::fs::write(ws.path().join("u.txt"), "v2\n").unwrap();
        agent.undo_last_edit().unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("u.txt")).unwrap(),
            "v1\n"
        );
        agent.undo_last_edit().unwrap();
        assert!(!ws.path().join("u.txt").exists());
    }

    #[test]
    fn transient_http_error_retries_and_succeeds() {
        struct FlakyProvider {
            calls: std::sync::Mutex<usize>,
        }
        impl Provider for FlakyProvider {
            fn name(&self) -> &str {
                "flaky"
            }
            fn stream(
                &self,
                _request: &ChatRequest<'_>,
                sink: &mut dyn FnMut(StreamEvent) -> bool,
            ) -> Result<StreamOutcome> {
                let mut n = self.calls.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    return Err(Error::TransientHttp {
                        message: "429 Too Many Requests".into(),
                        retry_after: Some(Duration::from_millis(10)),
                    });
                }
                sink(StreamEvent::Text("recovered".into()));
                Ok(StreamOutcome {
                    blocks: vec![ContentBlock::text("recovered")],
                    stop_reason: "stop".into(),
                    usage: Usage::default(),
                })
            }
        }

        let ws = temp_workspace("agent-retry");
        let mut agent = Agent::new(
            Arc::new(FlakyProvider {
                calls: std::sync::Mutex::new(0),
            }),
            ToolRegistry::builtin(false),
            settings(),
            ToolContext::new(ws.path(), false),
        );
        let report = agent.run_turn("hi", &mut QuietUi).unwrap();
        assert_eq!(report.text, "recovered");
    }

    #[test]
    fn ctrl_c_cancels_running_bash_tool_and_rolls_back() {
        let ws = temp_workspace("agent-cancel-bash");
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "bash".into(),
                input: json!({"command": "sleep 30", "timeout_ms": 20000}),
            }],
            vec![ContentBlock::text("unreachable")],
        ]));
        let mut agent = Agent::new(
            provider,
            ToolRegistry::builtin(true),
            settings(),
            ToolContext::new(ws.path(), true),
        );
        let cancel = agent.cancel_handle();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            cancel.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let err = agent.run_turn("sleep", &mut QuietUi).unwrap_err();
        canceller.join().unwrap();

        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(agent.messages().is_empty());
    }

    #[test]
    fn undo_hardening_skips_noop_supports_force_and_drop_and_clear_resets_approvals() {
        let ws = temp_workspace("agent-undo-hardening");
        std::fs::write(ws.path().join("same.txt"), "unchanged\n").unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "write".into(),
                input: json!({"path": "same.txt", "content": "unchanged\n"}),
            }],
            vec![ContentBlock::ToolUse {
                id: "c2".into(),
                name: "write".into(),
                input: json!({"path": "first.txt", "content": "v1\n"}),
            }],
            vec![ContentBlock::ToolUse {
                id: "c3".into(),
                name: "edit".into(),
                input: json!({"path": "first.txt", "old_string": "v1", "new_string": "v2"}),
            }],
            vec![ContentBlock::text("done")],
        ]));
        let mut cfg = settings();
        cfg.approval = ApprovalMode::Ask;
        let mut agent = Agent::new(
            provider,
            ToolRegistry::builtin(false),
            cfg,
            ToolContext::new(ws.path(), false),
        );

        struct AlwaysAllowUi;
        impl Ui for AlwaysAllowUi {
            fn confirm_tool(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
                ApprovalDecision::AllowToolForSession
            }
        }
        agent.run_turn("edits", &mut AlwaysAllowUi).unwrap();
        // `same.txt` was a no-op write, so only `first.txt` write + edit were pushed.
        assert_eq!(agent.undo_count(), 2);
        assert_eq!(agent.always_allowed_tools(), vec!["edit", "write"]);

        // External modification blocks normal undo, drop removes top entry so earlier entry succeeds.
        std::fs::write(ws.path().join("first.txt"), "external\n").unwrap();
        assert!(agent.undo_last_edit().is_err());
        assert!(agent.drop_last_undo().unwrap().contains("dropped"));
        assert_eq!(agent.undo_count(), 1);
        // Force undo removes `first.txt` even though it was externally modified.
        assert!(agent.undo_last_edit_with(true).unwrap().contains("removed"));
        assert!(!ws.path().join("first.txt").exists());

        agent.clear();
        assert!(agent.always_allowed_tools().is_empty());
        assert_eq!(agent.undo_count(), 0);
    }

    #[test]
    fn approval_cancel_aborts_and_rolls_back_turn() {
        let ws = temp_workspace("agent-approval-cancel");
        let mut cfg = settings();
        cfg.approval = ApprovalMode::Ask;
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "write".into(),
            input: json!({"path": "a.txt", "content": "hello"}),
        }]]));
        let mut agent = Agent::new(
            provider,
            ToolRegistry::builtin(false),
            cfg,
            ToolContext::new(ws.path(), false),
        );
        struct CancelUi;
        impl Ui for CancelUi {
            fn confirm_tool(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
                ApprovalDecision::Cancel
            }
        }
        let err = agent.run_turn("write a.txt", &mut CancelUi).unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(agent.messages().is_empty());
        assert!(!ws.path().join("a.txt").exists());
    }
}
