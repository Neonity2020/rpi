//! Synchronous provider ↔ tool turn loop, approval gating, and context governance.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::Value;

use crate::approval::{self, ApprovalDecision, ApprovalMode, ApprovalRequest};
use crate::context;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, Message};
use crate::tools::ToolOutcome;
use crate::ui::{Ui, preview_args};

use super::retry::OwnedRequest;
use super::{Agent, CompactionReport, TurnReport};

struct DiscardUi;

impl Ui for DiscardUi {}

impl Agent {
    /// Condense earlier turns via LLM summarization (or prune old tool outputs if
    /// there is only one turn so far). Returns `Ok(None)` when nothing can be compacted.
    pub fn compact(
        &mut self,
        focus: Option<&str>,
        ui: &mut dyn Ui,
    ) -> Result<Option<CompactionReport>> {
        self.cancel.store(false, Ordering::SeqCst);
        ui.on_turn_start();
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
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
    /// Failed turns that reached a mutating tool retain their tool results and
    /// a failure marker. Earlier failures roll back the turn.
    pub fn run_turn(&mut self, input: &str, ui: &mut dyn Ui) -> Result<TurnReport> {
        self.failed_turn_recorded = false;
        self.reset_cancel();
        self.run_turn_inner(input, ui)
    }

    /// Run a turn with a cancellation flag owned by the caller from submission.
    pub(crate) fn run_turn_with_cancel(
        &mut self,
        input: &str,
        ui: &mut dyn Ui,
        cancel: Arc<AtomicBool>,
    ) -> Result<TurnReport> {
        self.failed_turn_recorded = false;
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let previous = std::mem::replace(&mut self.cancel, Arc::clone(&cancel));
        self.ctx.cancel = cancel;
        let result = self.run_turn_inner(input, ui);
        self.ctx.cancel = Arc::clone(&previous);
        self.cancel = previous;
        result
    }

    fn run_turn_inner(&mut self, input: &str, ui: &mut dyn Ui) -> Result<TurnReport> {
        if input.trim().is_empty() {
            return Err(Error::Provider("prompt is empty".to_string()));
        }
        let turn_start = self.messages.len();
        let mut pre_turn_backup: Option<Vec<Message>> = None;
        let mut compacted = false;
        let mut auto_compacted_llm = false;
        ui.on_turn_start();
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let started = Instant::now();
        let usage_before = self.usage;
        self.messages.push(Message::user(input));

        let specs = self.active_tool_specs();
        let mut transcript = String::new();
        let mut steps = 0usize;
        let mut tool_calls = 0usize;
        let mut attempted_mutation = false;

        loop {
            if self.settings.auto_compact
                && let Err(error) = self.govern_context(
                    ui,
                    &mut pre_turn_backup,
                    &mut compacted,
                    &mut auto_compacted_llm,
                    turn_start,
                )
            {
                return Err(self.fail_turn(error, pre_turn_backup, turn_start, attempted_mutation));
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
                    return Err(self.fail_turn(
                        error,
                        pre_turn_backup,
                        turn_start,
                        attempted_mutation,
                    ));
                }
            };
            ui.on_assistant_end();
            if self.cancel.load(Ordering::SeqCst) {
                return Err(self.fail_turn(
                    Error::Cancelled,
                    pre_turn_backup,
                    turn_start,
                    attempted_mutation,
                ));
            }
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
                    usage: self.usage.delta_since(usage_before),
                    elapsed: started.elapsed(),
                    compacted,
                });
            }

            let mut results = Vec::with_capacity(calls.len());
            for (id, name, input) in calls {
                if self.cancel.load(Ordering::SeqCst) {
                    results.push(ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: "not executed: turn interrupted".to_string(),
                        is_error: true,
                    });
                    continue;
                }
                tool_calls += 1;
                ui.on_tool_start(&name, &input);
                let tool_started = Instant::now();
                let result = self.execute_tool(&name, &input, ui, &mut attempted_mutation);
                if attempted_mutation || !self.cancel.load(Ordering::SeqCst) {
                    ui.on_tool_result(&name, &result, tool_started.elapsed());
                }
                results.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: result.content,
                    is_error: result.is_error,
                });
            }
            self.messages.push(Message::tool_results(results));
            if self.cancel.load(Ordering::SeqCst) {
                return Err(self.fail_turn(
                    Error::Cancelled,
                    pre_turn_backup,
                    turn_start,
                    attempted_mutation,
                ));
            }
            if self.settings.max_steps > 0 && steps >= self.settings.max_steps {
                ui.on_notice(&format!(
                    "reached max steps ({}); send another prompt to continue",
                    self.settings.max_steps
                ));
                return Ok(TurnReport {
                    text: transcript,
                    steps,
                    tool_calls,
                    usage: self.usage.delta_since(usage_before),
                    elapsed: started.elapsed(),
                    compacted,
                });
            }
        }
    }

    fn execute_tool(
        &mut self,
        name: &str,
        input: &Value,
        ui: &mut dyn Ui,
        attempted_mutation: &mut bool,
    ) -> ToolOutcome {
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

        if self.cancel.load(Ordering::SeqCst) {
            return ToolOutcome::err("interrupted by user");
        }
        let undo_prep = if matches!(name, "write" | "edit") {
            self.prepare_undo(input)
        } else {
            None
        };

        *attempted_mutation |= approval::is_mutating_tool(name);
        let outcome = self.tools.run(name, input, &self.ctx);
        if !outcome.is_error
            && let Some((path, display, before)) = undo_prep
        {
            self.push_undo(path, display, before);
        }
        outcome
    }

    fn fail_turn(
        &mut self,
        error: Error,
        backup: Option<Vec<Message>>,
        turn_start: usize,
        attempted_mutation: bool,
    ) -> Error {
        if attempted_mutation {
            let status = if matches!(&error, Error::Cancelled) {
                "[rpi] Turn interrupted after running tools."
            } else {
                "[rpi] Turn failed after running tools."
            };
            self.messages
                .push(Message::assistant(vec![ContentBlock::text(status)]));
            self.failed_turn_recorded = true;
        } else if let Some(saved) = backup {
            self.messages = saved;
        } else {
            self.messages.truncate(turn_start);
        }
        self.last_input_tokens = None;
        error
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
}
