//! Items: content blocks with the role that authored them.
//!
//! Owned by #51: Define canonical content blocks and the provider interface.
//!
//! An [`Item`] is the unit a canonical request orders: one role and the blocks
//! it contributed. It is not necessarily one provider message. An adapter may
//! merge adjacent items (all the results for one assistant turn's tool calls
//! go in one Anthropic user message) or split one (OpenAI Responses sends each
//! tool call as its own input item).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::block::{ContentBlock, ToolCallBlock, ToolResultBlock};

/// Who authored an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Input to the model: the person's messages, tool results, and other
    /// content the harness supplies on their behalf.
    User,
    /// Output from the model.
    Assistant,
    /// Instructions from the harness placed in the sequence after the
    /// preamble, such as a notice that permissions changed. Adapters for
    /// providers without such a role send it as user content and record the
    /// conversion.
    System,
}

impl Role {
    /// The name this role serializes with, such as `"assistant"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One role's contribution to a sequence: an ordered list of blocks.
///
/// ```
/// use serde_json::json;
/// use verona_content::block::{ContentBlock, ToolCallBlock};
/// use verona_content::item::{Item, Role};
///
/// let item = Item::assistant(vec![
///     ContentBlock::text("Reading it now."),
///     ToolCallBlock::new("call_1", "read", json!({"path": "a.rs"})).into(),
/// ]);
/// assert_eq!(item.role, Role::Assistant);
/// assert_eq!(item.tool_calls().count(), 1);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Who authored the blocks.
    pub role: Role,
    /// The blocks, in order.
    pub content: Vec<ContentBlock>,
}

impl Item {
    /// An item with the given role and blocks.
    #[must_use]
    pub const fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self { role, content }
    }

    /// A user item.
    #[must_use]
    pub const fn user(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::User, content)
    }

    /// An assistant item.
    #[must_use]
    pub const fn assistant(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Assistant, content)
    }

    /// A system item.
    #[must_use]
    pub const fn system(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::System, content)
    }

    /// An item holding a single text block.
    #[must_use]
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self::new(role, vec![ContentBlock::text(text)])
    }

    /// The tool calls in this item, in order.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCallBlock> {
        self.content.iter().filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    /// The tool results in this item, in order.
    pub fn tool_results(&self) -> impl Iterator<Item = &ToolResultBlock> {
        self.content.iter().filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{ReasoningBlock, ToolResultBlock};
    use serde_json::json;

    #[test]
    fn items_round_trip() {
        let items = vec![
            Item::text(Role::System, "Permissions changed."),
            Item::user(vec![ContentBlock::text("Read a.rs")]),
            Item::assistant(vec![
                ReasoningBlock {
                    text: "Use the read tool.".into(),
                    ..ReasoningBlock::default()
                }
                .into(),
                ToolCallBlock::new("c1", "read", json!({"path": "a.rs"})).into(),
            ]),
            Item::user(vec![
                ToolResultBlock::new("c1", vec![ContentBlock::text("fn main() {}")]).into(),
            ]),
        ];
        let json = serde_json::to_string(&items).expect("serialize");
        let back: Vec<Item> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, items);
    }

    #[test]
    fn role_names_match_serde() {
        for role in [Role::User, Role::Assistant, Role::System] {
            assert_eq!(
                serde_json::to_value(role).expect("serialize"),
                role.as_str()
            );
        }
    }

    #[test]
    fn calls_and_results_are_found_in_order() {
        let item = Item::user(vec![
            ToolResultBlock::new("b", vec![]).into(),
            ContentBlock::text("and"),
            ToolResultBlock::new("a", vec![]).into(),
        ]);
        let ids: Vec<_> = item.tool_results().map(|r| r.call_id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);
        assert_eq!(item.tool_calls().count(), 0);
    }
}
