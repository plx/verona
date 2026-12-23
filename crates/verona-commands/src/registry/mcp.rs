//! Server-advertised prompts for the slash command registry (#237).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt::Debug, pin::Pin};
use verona_tools::result::ToolError;

/// A prompt definition from an MCP server's paginated prompts/list results.
#[derive(Debug, Clone, Deserialize)]
pub struct Prompt {
    /// Original server-side name.
    pub name: String,
    /// Optional user-facing purpose supplied by the server.
    pub description: Option<String>,
    /// Ordered server-declared argument names for positional invocation.
    #[serde(default)]
    pub arguments: Vec<Argument>,
}

/// One string argument accepted by an MCP prompt.
#[derive(Debug, Clone, Deserialize)]
pub struct Argument {
    /// Name sent in prompts/get.
    pub name: String,
    /// Whether invocation must supply a value.
    #[serde(default)]
    pub required: bool,
}

/// A user or assistant message in the server's original order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// MCP prompt role.
    pub role: Role,
    /// Original MCP content block, including native media and embedded resources.
    pub content: Value,
}

/// Roles permitted in an MCP prompt response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// User input.
    User,
    /// An assistant response or continuation.
    Assistant,
}

/// Asynchronous prompts/get result. The invoking client sees the error with its causes.
pub type Response<'a> = Pin<Box<dyn Future<Output = Result<Vec<Message>, ToolError>> + Send + 'a>>;

/// A connected server's prompt client. The MCP host supplies this together
/// with its unmodified prompts/list descriptors.
pub trait PromptClient: Debug + Send + Sync {
    /// Invokes the named prompt with the server's original argument names.
    fn get<'a>(&'a self, name: &'a str, arguments: BTreeMap<String, String>) -> Response<'a>;
}
