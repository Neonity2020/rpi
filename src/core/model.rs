//! Provider-neutral conversation model.
//!
//! Everything above the provider layer (agent loop, session store, UI) speaks
//! this model; each provider translates it to its own wire format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who produced a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// One piece of message content.
///
/// `Thinking` is kept separate from `Text` so providers that expose reasoning
/// traces can stream them without polluting the visible answer or the session
/// transcript that gets replayed to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock::Text { text: text.into() }
    }

    pub fn is_tool_use(&self) -> bool {
        matches!(self, ContentBlock::ToolUse { .. })
    }
}

/// A single conversation turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub blocks: Vec<ContentBlock>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Message {
            role: Role::User,
            blocks: vec![ContentBlock::text(text)],
        }
    }

    pub fn assistant(blocks: Vec<ContentBlock>) -> Self {
        Message {
            role: Role::Assistant,
            blocks,
        }
    }

    /// Build a user message that carries tool results back to the model.
    pub fn tool_results(results: Vec<ContentBlock>) -> Self {
        Message {
            role: Role::User,
            blocks: results,
        }
    }

    /// Concatenate every visible text block.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let ContentBlock::Text { text } = block {
                out.push_str(text);
            }
        }
        out
    }

    /// Concatenate every reasoning block.
    pub fn thinking(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let ContentBlock::Thinking { text } = block {
                out.push_str(text);
            }
        }
        out
    }

    pub fn tool_uses(&self) -> Vec<(&str, &str, &Value)> {
        self.blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, input } => {
                    Some((id.as_str(), name.as_str(), input))
                }
                _ => None,
            })
            .collect()
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Token accounting reported by the provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_creation_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
    }

    pub fn delta_since(&self, before: Usage) -> Usage {
        Usage {
            input_tokens: self.input_tokens.saturating_sub(before.input_tokens),
            output_tokens: self.output_tokens.saturating_sub(before.output_tokens),
            cache_read_tokens: self
                .cache_read_tokens
                .saturating_sub(before.cache_read_tokens),
            cache_creation_tokens: self
                .cache_creation_tokens
                .saturating_sub(before.cache_creation_tokens),
        }
    }

    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_only_reports_text_and_ignores_thinking() {
        let msg = Message::assistant(vec![
            ContentBlock::Thinking { text: "hmm".into() },
            ContentBlock::text("hello"),
        ]);
        assert_eq!(msg.text(), "hello");
        assert_eq!(msg.thinking(), "hmm");
    }

    #[test]
    fn tool_use_roundtrips_through_json() {
        let block = ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "read".into(),
            input: json!({"path": "a.txt"}),
        };
        let encoded = serde_json::to_string(&block).unwrap();
        assert!(encoded.contains("\"type\":\"tool_use\""));
        let decoded: ContentBlock = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, block);
    }

    #[test]
    fn tool_result_is_error_defaults_to_false() {
        let block: ContentBlock =
            serde_json::from_str(r#"{"type":"tool_result","tool_use_id":"x","content":"ok"}"#)
                .unwrap();
        assert!(matches!(
            block,
            ContentBlock::ToolResult {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn usage_accumulates() {
        let mut usage = Usage {
            input_tokens: 2,
            output_tokens: 3,
            cache_read_tokens: 10,
            cache_creation_tokens: 4,
        };
        usage.add(Usage {
            input_tokens: 5,
            output_tokens: 1,
            cache_read_tokens: 20,
            cache_creation_tokens: 0,
        });
        assert_eq!(usage.total(), 11);
        assert_eq!(usage.cache_read_tokens, 30);
        assert_eq!(usage.cache_creation_tokens, 4);
    }
}
