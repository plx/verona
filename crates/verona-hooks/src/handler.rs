//! Typed lifecycle events and ordered host subscriptions (#261).

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use verona_content::{block::ToolCallBlock, item::Item};
use verona_model::{
    id::{AttemptId, InvocationId, MessageId, OperationId, ScopeId, SessionId},
    operation::OperationState,
    refs::EventRef,
};
use verona_tools::result::ToolResult;

/// A point in the engine lifecycle. Handlers subscribe to individual points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Point {
    /// First startup of a session.
    SessionStart,
    /// Orderly termination of a session.
    SessionEnd,
    /// A model call before authorization and dispatch.
    BeforeTool,
    /// A recorded tool outcome, including blocked or failed calls.
    AfterTool,
    /// A message from the user, excluding notices and other hooks.
    UserMessage,
    /// A turn has stopped. The session may continue.
    Stop,
    /// A new scope attempt.
    ScopeEnter,
    /// A closed scope attempt.
    ScopeClose,
}

/// Why the engine stopped a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    /// The model ended its turn.
    EndTurn,
    /// The client interrupted execution.
    Interrupted,
    /// A different provider stop reason.
    Provider,
    /// Maximum number of iterations.
    IterationLimit,
    /// Session or scope budget reached.
    BudgetLimit,
}

/// The event as seen by one handler. Tool input replacements are visible to
/// subsequent handlers, while the model's original output stays immutable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "point", rename_all = "snake_case")]
pub enum Event {
    /// The initial session startup.
    SessionStart,
    /// Host-requested termination, before sealing the journal.
    SessionEnd,
    /// A model proposal before any authorization decision.
    BeforeTool {
        /// The model invocation making the proposal.
        invocation_id: InvocationId,
        /// The proposal, with any earlier input edits.
        call: ToolCallBlock,
    },
    /// The outcome recorded by the scheduler.
    AfterTool {
        /// The invocation that proposed the call.
        invocation_id: InvocationId,
        /// The tool operation, distinct from the hook operation.
        operation_id: OperationId,
        /// The authorized or refused call.
        call: ToolCallBlock,
        /// The observed operation state.
        state: OperationState,
        /// Model-facing result, when available.
        result: Option<Box<ToolResult>>,
    },
    /// User input as accepted by the engine.
    UserMessage {
        /// The durable inbox receipt.
        message_id: MessageId,
        /// The frozen message.
        item: Item,
    },
    /// Normal turn termination.
    Stop {
        /// The engine's stop reason.
        reason: Stop,
    },
    /// A context transition opened an attempt.
    ScopeEnter {
        /// Logical scope.
        scope_id: ScopeId,
        /// This attempt.
        attempt_id: AttemptId,
    },
    /// A context transition closed an attempt.
    ScopeClose {
        /// Logical scope.
        scope_id: ScopeId,
        /// The closed attempt.
        attempt_id: AttemptId,
    },
}

impl Event {
    /// The subscription point for this event.
    #[must_use]
    pub const fn point(&self) -> Point {
        match self {
            Self::SessionStart => Point::SessionStart,
            Self::SessionEnd => Point::SessionEnd,
            Self::BeforeTool { .. } => Point::BeforeTool,
            Self::AfterTool { .. } => Point::AfterTool,
            Self::UserMessage { .. } => Point::UserMessage,
            Self::Stop { .. } => Point::Stop,
            Self::ScopeEnter { .. } => Point::ScopeEnter,
            Self::ScopeClose { .. } => Point::ScopeClose,
        }
    }
}

/// Immutable request recorded before invoking the handler.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// The host-provided registration name.
    pub handler: String,
    /// Session whose lifecycle is being observed.
    pub session_id: SessionId,
    /// The source event when this notification follows a journal event.
    pub source: Option<EventRef>,
    /// Input visible to this handler.
    pub event: Event,
}

/// One handler's decision. Handlers cannot approve tool execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// Continue to the next handler.
    Continue {},
    /// End the pre-tool chain with a failed tool result.
    Block {
        /// Nonempty explanation for the model.
        reason: String,
    },
    /// Replace only the arguments of a proposed tool. The new arguments
    /// still pass through ordinary capability and permission checks.
    ModifyInput {
        /// Complete replacement arguments.
        input: Map<String, Value>,
    },
    /// Replace proposed arguments and supply context in the same decision.
    ModifyInputAndAddContext {
        /// Complete replacement arguments, still subject to authorization.
        input: Map<String, Value>,
        /// Nonempty text from the external handler.
        text: String,
    },
    /// Queue a message from this external source at the next input boundary.
    AddContext {
        /// Nonempty text to add to the session.
        text: String,
    },
}

impl Outcome {
    /// Check applicability before recording or applying a response.
    ///
    /// # Errors
    /// Rejects blank messages, attempts to change an already-observed event
    /// and context additions to a session being sealed.
    pub fn validate(&self, point: Point) -> Result<(), &'static str> {
        match self {
            Self::Block { reason } if reason.trim().is_empty() => Err("empty hook block reason"),
            Self::Block { .. }
            | Self::ModifyInput { .. }
            | Self::ModifyInputAndAddContext { .. }
                if point != Point::BeforeTool =>
            {
                Err("only a proposed tool can be blocked or edited")
            }
            Self::AddContext { text } | Self::ModifyInputAndAddContext { text, .. }
                if text.trim().is_empty() =>
            {
                Err("empty hook context")
            }
            Self::AddContext { .. } if point == Point::SessionEnd => {
                Err("cannot add context while ending a session")
            }
            _ => Ok(()),
        }
    }
}

/// How a registration handles failure before tool dispatch (#277).
/// The engine records a failed operation under either policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    /// Withhold the failed handler's tool proposal.
    #[default]
    Block,
    /// Proceed to later handlers and ordinary tool authorization.
    Continue,
}

/// A host-provided handler. The engine records each run as a separate
/// operation. Implementations must cooperate with cancellation by dropping
/// pending work when their future is dropped.
#[async_trait]
pub trait Handler: Send + Sync {
    /// How to handle a failed pre-tool run. Explicit refusals and
    /// interruptions always stop dispatch.
    fn failure_policy(&self) -> FailurePolicy {
        FailurePolicy::Block
    }

    /// Observe a single event.
    ///
    /// # Errors
    /// Return a diagnostic on failure. Failed pre-tool handlers withhold
    /// dispatch by default. Failures at observational points never undo the event.
    async fn run(&self, request: &Request) -> Result<Outcome, String>;
}

/// Ordered host registrations. No hooks are discovered or installed implicitly.
#[derive(Clone, Default)]
pub struct Registry(Vec<(Point, String, Arc<dyn Handler>)>);

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(point, name, _)| (point, name)))
            .finish()
    }
}

impl Registry {
    /// Subscribe a handler to a point in registration order.
    ///
    /// # Errors
    /// Returns an error for blank or duplicate names at the same point.
    pub fn register(
        &mut self,
        point: Point,
        name: impl Into<String>,
        handler: Arc<dyn Handler>,
    ) -> Result<(), &'static str> {
        let name = name.into();
        if name.trim().is_empty() || self.matching(point).any(|(n, _)| n == name) {
            return Err("expected a unique nonempty handler name at this hook point");
        }
        self.0.push((point, name, handler));
        Ok(())
    }

    /// Handlers at this point in registration order.
    pub fn matching(&self, point: Point) -> impl Iterator<Item = (&str, &Arc<dyn Handler>)> {
        self.0
            .iter()
            .filter_map(move |(p, name, handler)| (*p == point).then_some((name.as_str(), handler)))
    }
}

#[cfg(test)]
mod tests;
