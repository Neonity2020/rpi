//! Model context window defaults and ASCII/CJK token estimation.

use crate::model::{ContentBlock, Message};
use crate::provider::ToolSpec;

/// Default context window size (in tokens) for a `(provider, model)` pair.
pub fn default_context_window(provider: &str, model: &str) -> u64 {
    let provider = provider.trim().to_ascii_lowercase();
    let model = model.trim().to_ascii_lowercase();

    if model.starts_with("minimax-m2") {
        204_800
    } else if provider == "mimo"
        || provider == "minimax"
        || model.contains("mimo-v2.6")
        || model.starts_with("minimax-m3")
        || model.starts_with("minimax-m4")
        || model.starts_with("gpt-4.1")
        || model.starts_with("gemini-")
    {
        1_000_000
    } else if provider == "anthropic"
        || model.starts_with("claude-")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
        || model.starts_with("gpt-5")
    {
        200_000
    } else {
        128_000
    }
}

/// Approximate token count for arbitrary text (ASCII ~4 bytes/tok, non-ASCII ~1.5 tok/char).
pub fn estimate_text_tokens(text: &str) -> u64 {
    let mut ascii_bytes = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    (ascii_bytes.div_ceil(4) + non_ascii_chars.saturating_mul(3).div_ceil(2)) as u64
}

/// Approximate token count of one message as replayed to the provider.
///
/// `Thinking` blocks are excluded because neither provider replays them.
pub fn estimate_message_tokens(message: &Message) -> u64 {
    let content_tokens: u64 = message
        .blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => estimate_text_tokens(text),
            ContentBlock::Thinking { .. } => 0,
            ContentBlock::ToolUse { name, input, .. } => {
                estimate_text_tokens(name) + estimate_text_tokens(&input.to_string()) + 8
            }
            ContentBlock::ToolResult { content, .. } => estimate_text_tokens(content) + 8,
        })
        .sum();
    content_tokens + 4
}

/// Approximate token footprint of the tool schema definitions sent on every turn.
pub fn estimate_tools_tokens(tools: &[ToolSpec]) -> u64 {
    tools
        .iter()
        .map(|spec| {
            estimate_text_tokens(&spec.name)
                + estimate_text_tokens(&spec.description)
                + estimate_text_tokens(&spec.schema.to_string())
                + 12
        })
        .sum()
}

/// Snapshot of current context budget usage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextStats {
    pub system_tokens: u64,
    pub tools_tokens: u64,
    pub messages_tokens: u64,
    pub total_estimated_tokens: u64,
    pub last_reported_input_tokens: Option<u64>,
    pub context_window: u64,
    pub auto_compact: bool,
    pub message_count: usize,
}

impl ContextStats {
    /// Best available estimate of the next request's input token count.
    pub fn effective_tokens(&self) -> u64 {
        self.last_reported_input_tokens
            .map_or(self.total_estimated_tokens, |reported| {
                reported.max(self.total_estimated_tokens)
            })
    }

    /// Percentage of the configured context window currently occupied.
    pub fn utilization_pct(&self) -> f64 {
        (self.effective_tokens() as f64 * 100.0) / (self.context_window.max(1) as f64)
    }
}

/// Threshold (in input tokens) at which automatic governance triggers.
pub fn auto_compact_threshold(context_window: u64, max_tokens: u32) -> u64 {
    (context_window * 80 / 100)
        .saturating_sub(max_tokens as u64)
        .max(context_window / 2)
}
