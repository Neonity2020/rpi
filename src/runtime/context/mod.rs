//! Context window governance: token accounting, Tier-1 tool-result pruning,
//! Tier-2 conversation compaction, and Tier-3 turn dropping.
//!
//! Governance never mutates an in-flight `ToolUse` <-> `ToolResult` pair:
//! pruning keeps the `ToolResult` block (with its `tool_use_id`) intact while
//! replacing oversized historical output with a compact stub, and compaction
//! only splits at plain user-turn boundaries.

mod budget;
mod compact;

pub use budget::{
    ContextStats, auto_compact_threshold, default_context_window, estimate_message_tokens,
    estimate_text_tokens, estimate_tools_tokens,
};
pub use compact::{
    PRUNE_KEEP_RECENT_MESSAGES, PRUNE_MIN_TOOL_RESULT_BYTES, build_compacted_messages,
    build_compaction_prompt, build_fallback_summary, drop_oldest_turns, extract_initial_goal,
    find_safe_split, is_plain_user_message, prune_old_tool_results, turn_boundaries,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::compact::PRUNED_PREFIX;
    use super::*;
    use crate::model::{ContentBlock, Message, Role};

    #[test]
    fn default_context_windows_match_providers_and_models() {
        assert_eq!(default_context_window("mimo", "mimo-v2.6-pro"), 1_000_000);
        assert_eq!(default_context_window("minimax", "MiniMax-M4"), 1_000_000);
        assert_eq!(
            default_context_window("minimax", "MiniMax-M3.1-Flash"),
            1_000_000
        );
        assert_eq!(default_context_window("minimax", "MiniMax-M2.7"), 204_800);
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
