//! The interface every tool implements, whatever its source.
//!
//! Owned by #61: Tool trait, registry, metadata, and result model.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context::ToolContext;
use crate::meta::ToolMeta;
use crate::result::{ToolError, ToolResult};

/// A tool the model can call.
///
/// Built-in, MCP, script and client tools all implement this one trait. It
/// is object safe, so a registry holds tools as `Arc<dyn Tool>`.
///
/// The name, description, schemas and metadata describe the tool to the
/// model and to the harness. They should not change over a tool's life: the
/// registry snapshots them once, into a [`ToolDefinition`], when the tool is
/// registered.
///
/// [`call`](Self::call) receives arguments the harness has already parsed as
/// JSON. A tool returns `Ok` with a [`ToolResult`], whose error flag it may
/// set for a call that ran but failed in its own terms, or `Err` with a
/// [`ToolError`] when the call could not run. Either way the model sees a
/// tool result.
///
/// # Example
///
/// ```
/// use std::sync::Arc;
///
/// use async_trait::async_trait;
/// use serde_json::{Value, json};
/// use verona_tools::context::ToolContext;
/// use verona_tools::meta::ToolMeta;
/// use verona_tools::registry::{ToolOrigin, ToolRegistry};
/// use verona_tools::result::{ToolError, ToolResult};
/// use verona_tools::tool::Tool;
///
/// /// Adds two numbers.
/// #[derive(Debug)]
/// struct Add;
///
/// #[async_trait]
/// impl Tool for Add {
///     fn name(&self) -> &str {
///         "add"
///     }
///
///     fn description(&self) -> &str {
///         "Adds two numbers and returns the sum."
///     }
///
///     fn input_schema(&self) -> Value {
///         json!({
///             "type": "object",
///             "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
///             "required": ["a", "b"],
///         })
///     }
///
///     fn meta(&self) -> ToolMeta {
///         ToolMeta::read_only()
///     }
///
///     async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
///         ctx.check_cancelled()?;
///         let number = |key: &str| {
///             args.get(key)
///                 .and_then(Value::as_f64)
///                 .ok_or_else(|| ToolError::invalid_arguments(format!("`{key}` must be a number")))
///         };
///         let sum = number("a")? + number("b")?;
///         Ok(ToolResult::text(sum.to_string()).with_structured(json!({"sum": sum})))
///     }
/// }
///
/// # fn block_on<F: std::future::Future>(future: F) -> F::Output {
/// #     let mut future = std::pin::pin!(future);
/// #     let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
/// #     loop {
/// #         if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut cx) {
/// #             return output;
/// #         }
/// #     }
/// # }
/// let mut registry = ToolRegistry::new();
/// registry.register(ToolOrigin::Builtin, Arc::new(Add)).expect("registers");
///
/// let ctx = ToolContext::new("op-1");
/// let result = block_on(registry.call("add", &ctx, json!({"a": 2, "b": 3})));
/// assert!(!result.is_error);
/// assert_eq!(result.joined_text(), "5");
///
/// // A bad argument comes back as an error result the model can read.
/// let result = block_on(registry.call("add", &ctx, json!({"a": 2})));
/// assert!(result.is_error);
/// assert_eq!(result.joined_text(), "Invalid arguments: `b` must be a number");
/// ```
#[async_trait]
pub trait Tool: Send + Sync {
    /// The tool's name within its source, such as `read`. The registry adds
    /// the source's namespace in front of it.
    fn name(&self) -> &str;

    /// A description written for the model: what the tool does and when to
    /// use it.
    fn description(&self) -> &str;

    /// The JSON Schema for the arguments, an object schema.
    fn input_schema(&self) -> Value;

    /// The JSON Schema for the structured value of a successful result, if
    /// the tool declares one.
    fn output_schema(&self) -> Option<Value> {
        None
    }

    /// Behavior hints for permissions and scheduling.
    fn meta(&self) -> ToolMeta;

    /// Runs the tool.
    ///
    /// # Errors
    ///
    /// A [`ToolError`] when the call cannot run to completion. The caller
    /// lowers it to an error result for the model.
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError>;

    /// A snapshot of the tool's definition under its own name.
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_owned(),
            description: self.description().to_owned(),
            input_schema: self.input_schema(),
            output_schema: self.output_schema(),
            meta: self.meta(),
        }
    }
}

/// A snapshot of what a tool tells the model and the harness about itself.
///
/// The registry takes it once per tool, under the tool's qualified name, so
/// the definitions it hands out are byte-for-byte stable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolDefinition {
    /// The name the model calls the tool by.
    pub name: String,
    /// The description written for the model.
    pub description: String,
    /// The JSON Schema for the arguments.
    pub input_schema: Value,
    /// The JSON Schema for the structured result, if declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Behavior hints.
    pub meta: ToolMeta,
}

impl ToolDefinition {
    /// Describe a source tool using its local name, description and input schema.
    /// The initial metadata is conservative. Trusted sources can supply explicit hints.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            output_schema: None,
            meta: ToolMeta::conservative(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_is_object_safe() {
        fn takes_dyn(_tool: Option<&dyn Tool>) {}
        takes_dyn(None);
    }
}
