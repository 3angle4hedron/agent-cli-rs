//! Message, content-block and usage types shared by the API client, the tool
//! loop and the session transcript.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who produced a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// A message from the user (or a tool result sent on the user's behalf).
    User,
    /// A message from the model.
    Assistant,
}

impl Role {
    /// Wire name of the role.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One content block in a message.
///
/// The serialised shape matches the Anthropic Messages API for the block
/// kinds this CLI sends and reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Block {
    /// Plain text.
    #[serde(rename = "text")]
    Text {
        /// The text.
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// A request from the model to run one tool.
    #[serde(rename = "tool_use")]
    ToolUse {
        /// Correlation id echoed back in the tool result.
        id: String,
        /// Tool name.
        name: String,
        /// Tool input object.
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// The result of a tool call, sent in the next user message.
    #[serde(rename = "tool_result")]
    ToolResult {
        /// Id of the tool use this answers.
        tool_use_id: String,
        /// Text output of the tool.
        content: String,
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Extended-thinking text returned by the model; kept for fidelity, not replayed.
    #[serde(rename = "thinking")]
    Thinking {
        /// Thinking text.
        thinking: String,
    },
}

/// Prompt-caching marker placed on a block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControl {
    /// Always "ephemeral" for the Messages API.
    #[serde(rename = "type")]
    pub kind: String,
}

impl CacheControl {
    /// An ephemeral cache breakpoint.
    pub fn ephemeral() -> Self {
        CacheControl {
            kind: "ephemeral".to_string(),
        }
    }
}

impl Block {
    /// Build a text block.
    pub fn text(text: impl Into<String>) -> Self {
        Block::Text {
            text: text.into(),
            cache_control: None,
        }
    }

    /// Build a tool-result block.
    pub fn tool_result(tool_use_id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Block::ToolResult {
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            is_error,
            cache_control: None,
        }
    }

    /// Build a tool-use block (used by tests and mocks).
    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: serde_json::Value) -> Self {
        Block::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
            cache_control: None,
        }
    }

    /// True for a text block with no visible content.
    pub fn is_empty_text(&self) -> bool {
        match self {
            Block::Text { text, .. } => text.trim().is_empty(),
            _ => false,
        }
    }

    /// Attach (or clear) a cache breakpoint.
    pub fn set_cache(&mut self, cache: bool) {
        let marker = if cache { Some(CacheControl::ephemeral()) } else { None };
        match self {
            Block::Text { cache_control, .. }
            | Block::ToolUse { cache_control, .. }
            | Block::ToolResult { cache_control, .. } => *cache_control = marker,
            Block::Thinking { .. } => {}
        }
    }
}

/// One conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    /// Author of the message.
    pub role: Role,
    /// Content blocks in order.
    pub content: Vec<Block>,
}

impl Msg {
    /// A user message holding a single text block.
    pub fn user_text(text: impl Into<String>) -> Self {
        Msg {
            role: Role::User,
            content: vec![Block::text(text)],
        }
    }

    /// An assistant message from response blocks.
    pub fn assistant(content: Vec<Block>) -> Self {
        Msg {
            role: Role::Assistant,
            content,
        }
    }

    /// Concatenated visible text of the message.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                Block::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Ids of tool calls in this message.
    pub fn tool_use_ids(&self) -> Vec<String> {
        self.content
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }
}

/// Token counts reported by the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Fresh input tokens.
    #[serde(default)]
    pub input_tokens: u64,
    /// Output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Input tokens written to the prompt cache.
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    /// Input tokens read from the prompt cache.
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

impl Usage {
    /// Add another usage record into this one.
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(other.cache_creation_input_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .saturating_add(other.cache_read_input_tokens);
    }

    /// Total input-side tokens (fresh + cache write + cache read).
    pub fn total_input(&self) -> u64 {
        self.input_tokens + self.cache_creation_input_tokens + self.cache_read_input_tokens
    }

    /// True when no token count is nonzero.
    pub fn is_zero(&self) -> bool {
        self.total_input() == 0 && self.output_tokens == 0
    }
}

/// Response body of a Messages API call.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessagesResponse {
    /// Response id.
    #[serde(default)]
    pub id: String,
    /// Model that answered.
    #[serde(default)]
    pub model: String,
    /// Content blocks.
    #[serde(default)]
    pub content: Vec<Block>,
    /// Why the model stopped.
    #[serde(default)]
    pub stop_reason: Option<String>,
    /// Token usage.
    #[serde(default)]
    pub usage: Usage,
}

impl MessagesResponse {
    /// Tool calls requested in this response.
    pub fn tool_uses(&self) -> Vec<&Block> {
        self.content
            .iter()
            .filter(|block| matches!(block, Block::ToolUse { .. }))
            .collect()
    }

    /// Concatenated text blocks.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                Block::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_roundtrip() {
        let block = Block::tool_result("toolu_1", "ok", false);
        let json = serde_json::to_value(&block).unwrap();
        assert_eq!(json["type"], "tool_result");
        assert!(json.get("is_error").is_none());
        let back: Block = serde_json::from_value(json).unwrap();
        assert_eq!(back, block);
    }

    #[test]
    fn tool_use_parses_from_api_shape() {
        let json = serde_json::json!({"type":"tool_use","id":"toolu_9","name":"Read","input":{"file_path":"a.txt"}});
        let block: Block = serde_json::from_value(json).unwrap();
        match block {
            Block::ToolUse { id, name, input, .. } => {
                assert_eq!(id, "toolu_9");
                assert_eq!(name, "Read");
                assert_eq!(input["file_path"], "a.txt");
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn usage_adds_up() {
        let mut a = Usage {
            input_tokens: 10,
            output_tokens: 20,
            cache_creation_input_tokens: 30,
            cache_read_input_tokens: 40,
        };
        let b = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 4,
        };
        a.add(&b);
        assert_eq!(a.input_tokens, 11);
        assert_eq!(a.output_tokens, 22);
        assert_eq!(a.total_input(), 11 + 33 + 44);
    }

    #[test]
    fn cache_marker_only_on_requested_block() {
        let mut blocks = vec![Block::text("a"), Block::text("b")];
        blocks[1].set_cache(true);
        let json = serde_json::to_value(&blocks).unwrap();
        assert!(json[0].get("cache_control").is_none());
        assert_eq!(json[1]["cache_control"]["type"], "ephemeral");
        blocks[1].set_cache(false);
        let json = serde_json::to_value(&blocks).unwrap();
        assert!(json[1].get("cache_control").is_none());
    }
}
