//! Tier-1 tool-result pruning, Tier-2 compaction, and Tier-3 turn dropping.

use crate::model::{ContentBlock, Message, Role};

use super::budget::estimate_message_tokens;

/// Recent trailing messages untouched by Tier-1 tool-result pruning.
pub const PRUNE_KEEP_RECENT_MESSAGES: usize = 6;
/// Minimum byte length of an old `ToolResult` before Tier-1 pruning kicks in.
pub const PRUNE_MIN_TOOL_RESULT_BYTES: usize = 1024;

pub(super) const PRUNED_PREFIX: &str = "[pruned old tool output:";
const COMPACTED_PREFIX: &str = "[Compacted conversation summary";
const INITIAL_GOAL_PREFIX: &str = "Original user goal: ";

/// Tier-1 deterministic pruning: replace oversized historical tool outputs with
/// a short stub while keeping the most recent `keep_recent` messages intact.
pub fn prune_old_tool_results(
    messages: &mut [Message],
    keep_recent: usize,
    min_bytes: usize,
) -> usize {
    let cutoff = messages.len().saturating_sub(keep_recent);
    let mut pruned = 0usize;
    for message in &mut messages[..cutoff] {
        for block in &mut message.blocks {
            if let ContentBlock::ToolResult { content, .. } = block
                && content.len() > min_bytes
                && !content.starts_with(PRUNED_PREFIX)
            {
                let original_len = content.len();
                let preview = compact_preview(content, 240);
                *content = format!(
                    "{PRUNED_PREFIX} {original_len} bytes; preview: {preview} — re-run tool if needed]"
                );
                pruned += 1;
            }
        }
    }
    pruned
}

/// True when `message` starts a user prompt turn rather than carrying `ToolResult` blocks.
pub fn is_plain_user_message(message: &Message) -> bool {
    message.role == Role::User
        && !message
            .blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// Start indices of atomic conversation turns (`user + assistant + tool_use/tool_result*`).
pub fn turn_boundaries(messages: &[Message]) -> Vec<usize> {
    if messages.is_empty() {
        return Vec::new();
    }
    let mut starts = vec![0];
    for (index, message) in messages.iter().enumerate().skip(1) {
        if is_plain_user_message(message) {
            starts.push(index);
        }
    }
    starts
}

/// Extract the original user goal so repeated compactions never lose root intent.
pub fn extract_initial_goal(messages: &[Message]) -> Option<String> {
    for message in messages {
        if !is_plain_user_message(message) {
            continue;
        }
        let text = message.text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with(COMPACTED_PREFIX) {
            if let Some(goal) = trimmed.lines().find_map(|line| {
                line.trim()
                    .strip_prefix(INITIAL_GOAL_PREFIX)
                    .map(str::trim)
                    .filter(|goal| !goal.is_empty())
            }) {
                return Some(goal.to_string());
            }
            continue;
        }
        return Some(clip_utf8(trimmed, 400));
    }
    None
}

/// Find a safe index `split` (`>= 2`) to split `messages` into `[..split]` (to
/// summarize) and `[split..]` (to keep verbatim), ensuring we only split at a
/// plain user message and never separate a `ToolUse` from its `ToolResult`.
pub fn find_safe_split(messages: &[Message], keep_recent_tokens: u64) -> Option<usize> {
    if messages.len() < 3 {
        return None;
    }
    let mut tail_tokens = 0u64;
    let mut fallback: Option<usize> = None;

    for index in (1..messages.len()).rev() {
        tail_tokens = tail_tokens.saturating_add(estimate_message_tokens(&messages[index]));
        if index >= 2 && is_plain_user_message(&messages[index]) {
            if fallback.is_none() {
                fallback = Some(index);
            }
            if tail_tokens >= keep_recent_tokens {
                return Some(index);
            }
        }
    }
    fallback
}

/// Build the prompt sent to the model when summarizing `[..split]`.
pub fn build_compaction_prompt(messages: &[Message], focus: Option<&str>) -> String {
    let mut out = String::from(
        "Summarize the following earlier conversation turns into a concise, factual \
         engineering handoff note so work can continue seamlessly.\n\
         \n\
         Include:\n\
         1. User goal & key constraints\n\
         2. Decisions made & conventions discovered\n\
         3. Files read, created, or modified (exact paths and symbols)\n\
         4. Commands/tests run and their observed outcomes\n\
         5. Open issues or next steps\n\
         \n\
         Be concise and concrete. Do not invent file paths, symbols, or test results.\n",
    );
    if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
        out.push_str(&format!("\nFocus especially on: {focus}\n"));
    }
    out.push_str("\n---\n\n");

    for message in messages {
        let role = match message.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
        };
        for block in &message.blocks {
            match block {
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    out.push_str(&format!("[{role}] {}\n", clip_utf8(text.trim(), 2000)));
                }
                ContentBlock::Thinking { .. } => {}
                ContentBlock::ToolUse { name, input, .. } => {
                    out.push_str(&format!(
                        "[TOOL CALL] {name} {}\n",
                        clip_utf8(&input.to_string(), 400)
                    ));
                }
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    let tag = if *is_error {
                        "TOOL ERROR"
                    } else {
                        "TOOL RESULT"
                    };
                    out.push_str(&format!("[{tag}] {}\n", clip_utf8(content.trim(), 1500)));
                }
                _ => {}
            }
        }
    }
    out
}

/// Deterministic local summary used as a fallback if LLM compaction fails.
pub fn build_fallback_summary(messages: &[Message]) -> String {
    let mut requests: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let mut last_assistant: Option<String> = None;

    for message in messages {
        match message.role {
            Role::User => {
                if is_plain_user_message(message) {
                    let text = message.text();
                    let trimmed = text.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with(COMPACTED_PREFIX) {
                        requests.push(compact_preview(trimmed, 160));
                    }
                }
            }
            Role::Assistant => {
                for (_, name, input) in message.tool_uses() {
                    let detail = input
                        .get("path")
                        .or_else(|| input.get("command"))
                        .or_else(|| input.get("pattern"))
                        .and_then(|v| v.as_str())
                        .map(|s| format!("{name}({})", compact_preview(s, 60)))
                        .unwrap_or_else(|| name.to_string());
                    if !tools.contains(&detail) && tools.len() < 16 {
                        tools.push(detail);
                    }
                }
                let text = message.text();
                if !text.trim().is_empty() {
                    last_assistant = Some(compact_preview(text.trim(), 240));
                }
            }
        }
    }

    let mut lines = vec![format!(
        "Condensed {} earlier messages deterministically (LLM summary unavailable).",
        messages.len()
    )];
    if !requests.is_empty() {
        lines.push("Earlier requests:".to_string());
        for req in requests.iter().take(6) {
            lines.push(format!("- {req}"));
        }
    }
    if !tools.is_empty() {
        lines.push(format!("Tools used: {}", tools.join(", ")));
    }
    if let Some(note) = last_assistant {
        lines.push(format!("Last assistant note: {note}"));
    }
    lines.join("\n")
}

/// Assemble the compacted transcript while preserving strict role alternation
/// and anchoring the original user goal across repeated compactions.
pub fn build_compacted_messages(
    summary: &str,
    kept_tail: &[Message],
    initial_goal: Option<&str>,
) -> Vec<Message> {
    let mut body = String::new();
    if let Some(goal) = initial_goal.map(str::trim).filter(|g| !g.is_empty())
        && !summary.contains(INITIAL_GOAL_PREFIX)
    {
        body.push_str(&format!("{INITIAL_GOAL_PREFIX}{goal}\n\n"));
    }
    body.push_str(summary.trim());

    let mut out = Vec::with_capacity(2 + kept_tail.len());
    out.push(Message::user(format!(
        "{COMPACTED_PREFIX} — earlier turns were condensed to save context]\n\n{body}"
    )));
    out.push(Message::assistant(vec![ContentBlock::text(
        "Understood. I have the compacted context and will continue from here.",
    )]));
    out.extend_from_slice(kept_tail);
    out
}

/// Tier-3 deterministic safety net: drop the fewest oldest complete turn units
/// until remaining message tokens fit `target_messages_tokens` (while keeping
/// at least `keep_recent_turns` turns intact), replacing dropped turns with a
/// compact deterministic summary + anchored initial goal.
pub fn drop_oldest_turns(
    messages: &[Message],
    target_messages_tokens: u64,
    keep_recent_turns: usize,
) -> Option<(Vec<Message>, usize)> {
    let total_tokens: u64 = messages.iter().map(estimate_message_tokens).sum();
    if total_tokens <= target_messages_tokens {
        return None;
    }
    let boundaries = turn_boundaries(messages);
    let keep_recent = keep_recent_turns.max(1);
    if boundaries.len() <= keep_recent {
        return None;
    }

    let max_drop_turns = boundaries.len() - keep_recent;
    let initial_goal = extract_initial_goal(messages);

    for (drop_turns, &split) in boundaries
        .iter()
        .enumerate()
        .take(max_drop_turns + 1)
        .skip(1)
    {
        // Never replace an existing compacted summary pair by itself when no
        // real turn is being dropped.
        if drop_turns == 1
            && split == 2
            && messages[0]
                .text()
                .trim_start()
                .starts_with(COMPACTED_PREFIX)
        {
            continue;
        }
        let kept_slice = &messages[split..];
        let kept_tokens: u64 = kept_slice.iter().map(estimate_message_tokens).sum();
        if kept_tokens <= target_messages_tokens || drop_turns == max_drop_turns {
            let summary = build_fallback_summary(&messages[..split]);
            let compacted = build_compacted_messages(&summary, kept_slice, initial_goal.as_deref());
            let compacted_tokens: u64 = compacted.iter().map(estimate_message_tokens).sum();
            if compacted_tokens < total_tokens {
                return Some((compacted, drop_turns));
            }
        }
    }
    None
}

fn compact_preview(text: &str, max_bytes: usize) -> String {
    let joined: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ");
    clip_utf8(&joined, max_bytes)
}

fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text[..end].trim_end())
}
