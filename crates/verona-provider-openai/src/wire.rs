//! Wire types for offline Responses request lowering (#155).

pub use async_openai::types::responses as sdk;
use serde::Serialize;
use serde_json::{Map, Value};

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
