//! Context window governance: token accounting, Tier-1 tool-result pruning,
//! and Tier-2 conversation compaction.
//!
//! Governance never mutates an in-flight `ToolUse` <-> `ToolResult` pair:
//! pruning keeps the `ToolResult` block (with its `tool_use_id`) intact while
//! replacing oversized historical output with a compact stub, and compaction
//! only splits at plain user-turn boundaries.

use crate::model::{ContentBlock, Message, Role};
use crate::provider::ToolSpec;

/// Recent trailing messages untouched by Tier-1 tool-result pruning.
pub const PRUNE_KEEP_RECENT_MESSAGES: usize = 6;
/// Minimum byte length of an old `ToolResult` before Tier-1 pruning kicks in.
pub const PRUNE_MIN_TOOL_RESULT_BYTES: usize = 1024;

const PRUNED_PREFIX: &str = "[pruned old tool output:";
const COMPACTED_PREFIX: &str = "[Compacted conversation summary";
const INITIAL_GOAL_PREFIX: &str = "Original user goal: ";

/// Default context window size (in tokens) for a `(provider, model)` pair.
pub fn default_context_window(provider: &str, model: &str) -> u64 {
    let provider = provider.trim().to_ascii_lowercase();
    let model = model.trim().to_ascii_lowercase();

    if provider == "mimo"
        || model.contains("mimo-v2.6")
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_context_windows_match_providers_and_models() {
        assert_eq!(default_context_window("mimo", "mimo-v2.6-pro"), 1_000_000);
        assert_eq!(default_context_window("openai", "gpt-4.1-mini"), 1_000_000);
        assert_eq!(
            default_context_window("anthropic", "claude-sonnet-4-5"),
            200_000
        );
        assert_eq!(default_context_window("openai", "gpt-4o-mini"), 128_000);
    }

    #[test]
    fn token_estimation_accounts_for_cjk_and_ignores_thinking() {
        let msg = Message::assistant(vec![
            ContentBlock::Thinking {
                text: "internal".repeat(100),
            },
            ContentBlock::text("你好世界"),
        ]);
        let tokens = estimate_message_tokens(&msg);
        // 4 CJK chars -> 6 tokens + 4 overhead = 10; thinking must not inflate it.
        assert_eq!(tokens, 10);
        assert!(estimate_text_tokens("abcd") >= 1);
    }

    #[test]
    fn prune_old_tool_results_preserves_recent_and_tool_ids() {
        let big = "line1\nline2\n".repeat(200);
        let mut messages = vec![
            Message::user("turn 1"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "t1".into(),
                name: "read".into(),
                input: json!({"path": "a.rs"}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: big.clone(),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::text("done 1")]),
            Message::user("turn 2"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "t2".into(),
                name: "read".into(),
                input: json!({"path": "b.rs"}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "t2".into(),
                content: big.clone(),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::text("done 2")]),
        ];

        let pruned = prune_old_tool_results(&mut messages, 4, 512);
        assert_eq!(pruned, 1);
        match &messages[2].blocks[0] {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                assert_eq!(tool_use_id, "t1");
                assert!(content.starts_with(PRUNED_PREFIX));
            }
            other => panic!("unexpected block: {other:?}"),
        }
        match &messages[6].blocks[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content, &big);
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn find_safe_split_never_splits_tool_use_from_tool_result() {
        let messages = vec![
            Message::user("turn 1"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "ls".into(),
                input: json!({}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: "a.txt".repeat(200),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::text("answer 1")]),
            Message::user("turn 2"),
            Message::assistant(vec![ContentBlock::text("answer 2")]),
        ];

        // Even with a budget smaller than message[2], it must not split at index 2 (ToolResult).
        let split = find_safe_split(&messages, 1).unwrap();
        assert_eq!(split, 4);
        assert!(is_plain_user_message(&messages[split]));
    }

    #[test]
    fn build_compacted_messages_preserves_role_alternation() {
        let tail = vec![
            Message::user("next question"),
            Message::assistant(vec![ContentBlock::text("answer")]),
        ];
        let compacted = build_compacted_messages("Goal: build rpi", &tail, Some("build an agent"));
        assert_eq!(compacted.len(), 4);
        assert_eq!(compacted[0].role, Role::User);
        assert!(
            compacted[0]
                .text()
                .contains("Original user goal: build an agent")
        );
        assert_eq!(compacted[1].role, Role::Assistant);
        assert_eq!(compacted[2].role, Role::User);
        assert_eq!(compacted[3].role, Role::Assistant);
    }

    #[test]
    fn turn_boundaries_keeps_tool_exchanges_atomic() {
        let messages = vec![
            Message::user("turn 1"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "ls".into(),
                input: json!({}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: "a.txt".into(),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::text("done 1")]),
            Message::user("turn 2"),
            Message::assistant(vec![ContentBlock::text("done 2")]),
        ];
        assert_eq!(turn_boundaries(&messages), vec![0, 4]);
    }

    #[test]
    fn initial_goal_survives_repeated_compactions() {
        let first_pass = build_compacted_messages(
            "Step 1 done.",
            &[
                Message::user("follow-up"),
                Message::assistant(vec![ContentBlock::text("ok")]),
            ],
            Some("refactor auth module"),
        );
        assert_eq!(
            extract_initial_goal(&first_pass).as_deref(),
            Some("refactor auth module")
        );

        let second_pass = build_compacted_messages(
            "Step 2 done.",
            &[Message::user("final check")],
            extract_initial_goal(&first_pass).as_deref(),
        );
        assert!(
            second_pass[0]
                .text()
                .contains("Original user goal: refactor auth module")
        );
    }

    #[test]
    fn drop_oldest_turns_drops_fewest_complete_units_without_splitting_tools() {
        let messages = vec![
            Message::user("turn 1"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "a.rs"}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: "x".repeat(2000),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::text("read a.rs")]),
            Message::user("turn 2"),
            Message::assistant(vec![ContentBlock::text("ok 2")]),
            Message::user("turn 3"),
            Message::assistant(vec![ContentBlock::text("ok 3")]),
        ];

        // Target allows turn 2 + turn 3 to stay, so only turn 1 (4 messages) is dropped.
        let (compacted, dropped) = drop_oldest_turns(&messages, 100, 1).unwrap();
        assert_eq!(dropped, 1);
        assert!(compacted[0].text().contains("Original user goal: turn 1"));
        assert_eq!(compacted[2].text(), "turn 2");
        assert_eq!(compacted[4].text(), "turn 3");
    }

    #[test]
    fn drop_oldest_turns_does_not_degrade_existing_summary_without_progress() {
        let messages = build_compacted_messages(
            "Detailed LLM engineering handoff summary.",
            &[
                Message::user("current giant turn"),
                Message::assistant(vec![ContentBlock::text("word ".repeat(1000))]),
            ],
            Some("original goal"),
        );

        assert!(drop_oldest_turns(&messages, 100, 1).is_none());
    }

    #[test]
    fn fallback_summary_captures_user_requests_and_tools() {
        let messages = vec![
            Message::user("check Cargo.toml"),
            Message::assistant(vec![
                ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "read".into(),
                    input: json!({"path": "Cargo.toml"}),
                },
                ContentBlock::text("Checked Cargo.toml."),
            ]),
        ];
        let summary = build_fallback_summary(&messages);
        assert!(summary.contains("check Cargo.toml"), "{summary}");
        assert!(summary.contains("read(Cargo.toml)"), "{summary}");
        assert!(summary.contains("Checked Cargo.toml."), "{summary}");
    }
}
