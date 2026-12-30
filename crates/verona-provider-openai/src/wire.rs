//! Wire types for offline Responses request lowering (#155).

pub use async_openai::types::responses as sdk;
use serde::Serialize;
use serde_json::{Map, Value, json};
use verona_content::block::{ContentBlock, NativePayload};
use verona_content::item::Role;
use verona_types::BindingNamespace;

/// Stateless, streaming Responses body. Input and tools can contain an
/// original provider-native item with fields introduced after the pinned SDK.
#[derive(Debug, Serialize)]
pub(crate) struct Body<'a> {
    pub model: &'a str,
    pub stream: bool,
    pub store: bool,
    #[serde(skip_serializing_if = "<[&str]>::is_empty")]
    pub include: &'static [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<&'a str>,
    pub input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Value>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

/// What a text block keeps of the output message around it: its `phase`,
/// which a follow-up request repeats (#1268).
pub(crate) fn phase_payload(provider: BindingNamespace, phase: &str) -> NativePayload {
    NativePayload {
        provider,
        value: json!({"phase": phase}),
    }
}

/// The phase that `provider` gave the message of this block. Only text from
/// the assistant has one.
pub(crate) fn message_phase<'a>(
    role: Role,
    block: &'a ContentBlock,
    provider: &BindingNamespace,
) -> Option<&'a str> {
    let (Role::Assistant, ContentBlock::Text(text)) = (role, block) else {
        return None;
    };
    text.native
        .as_ref()
        .filter(|native| &native.provider == provider)
        .and_then(|native| native.value["phase"].as_str())
}
