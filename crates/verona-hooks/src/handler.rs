//! Typed lifecycle events, ordered subscriptions and outcome policy (#261, #1029).

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use verona_content::{block::ToolCallBlock, item::Item};
use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_model::{
    id::{AttemptId, InvocationId, MessageId, OperationId, ScopeId, SessionId},
    operation::OperationState,
    refs::EventRef,
};
use verona_tools::result::ToolResult;

use crate::error::{HandlerError, OutcomeError, RegisterError};

/// A point in the engine lifecycle. Handlers subscribe to individual points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// Logged under the name that settings and the recorded [`Event`] use (#1343).
impl Loggable for Point {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(match self {
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
            Self::BeforeTool => "before_tool",
            Self::AfterTool => "after_tool",
            Self::UserMessage => "user_message",
            Self::Stop => "stop",
            Self::ScopeEnter => "scope_enter",
            Self::ScopeClose => "scope_close",
        })
    }
}

/// Why the engine stopped a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    /// The model ended its turn.
    EndTurn,
    /// The client interrupted execution.
    Interrupted,
    /// A provider stop that did not end the turn, such as the output limit
    /// or a refusal. A stop sequence ends the turn, so it is [`Self::EndTurn`].
    Provider,
    /// Maximum number of iterations.
    IterationLimit,
    /// Session or scope budget reached.
    BudgetLimit,
}

/// The event as seen by one handler. Tool input replacements are visible to
/// subsequent handlers, while the model's original output stays immutable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
        /// Extra turns already required by stop hooks during this run.
        #[serde(default)]
        continuations: u32,
        /// Additional turns available to stop hooks at this boundary.
        /// Zero for hard stops and when a guard is exhausted.
        #[serde(default)]
        remaining: u32,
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
    /// Only an ordinary turn ending with room for another invocation
    /// can accept a stop hook's request.
    #[must_use]
    pub const fn can_continue(&self) -> bool {
        matches!(
            self,
            Self::Stop {
                reason: Stop::EndTurn,
                remaining: 1..,
                ..
            }
        )
    }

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

/// A handler name was empty or contained only whitespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected a nonblank hook handler name")]
pub struct HandlerNameError;

verona_types::validated_string! {
    /// A nonblank registration name. All whitespace and punctuation are
    /// significant. The registry enforces uniqueness at each hook point.
    ///
    /// The name is a label, never a secret. A log shows it (#1343), the journal
    /// stores it, and the model reads it when the hook withholds a call. Only a
    /// host, its settings or a trusted checkout's settings can choose one.
    #[derive(verona_log::Loggable)]
    #[loggable(
        public,
        reason = "A label from the host or trusted settings that the journal and the model already get"
    )]
    pub struct HandlerName(String);
    error = HandlerNameError;
    validate = |name: &str| if name.trim().is_empty() {
        Err(HandlerNameError)
    } else {
        Ok(())
    };
}

/// Immutable request recorded before invoking the handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RecordedHookRequest")]
pub struct Request {
    /// The host-provided registration name.
    pub handler: HandlerName,
    /// Session whose lifecycle is being observed.
    pub session_id: SessionId,
    /// The source event when this notification follows a journal event.
    pub source: Option<EventRef>,
    /// Input visible to this handler.
    pub event: Event,
}

/// The input of a recorded hook operation, before validating its handler name.
///
/// Older records could contain a blank name. Decode the complete record first
/// so replay can distinguish that case from malformed fields, including
/// duplicates. Only a successful conversion to [`Request`] can reach a handler.
#[derive(Deserialize)]
#[serde(rename = "Request")]
pub struct RecordedHookRequest {
    handler: String,
    session_id: SessionId,
    source: Option<EventRef>,
    event: Event,
}

impl std::fmt::Debug for RecordedHookRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordedHookRequest")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl TryFrom<RecordedHookRequest> for Request {
    type Error = HandlerNameError;

    fn try_from(record: RecordedHookRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            handler: HandlerName::new(record.handler)?,
            session_id: record.session_id,
            source: record.source,
            event: record.event,
        })
    }
}

/// One handler's decision. Handlers cannot approve tool execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// Continue to the next handler.
    Continue {},
    /// Ask for another model turn at a natural stop. The engine records
    /// the request even if the run has no continuation allowance left.
    RequireContinuation {
        /// Nonempty external feedback for the next invocation.
        reason: String,
    },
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
    pub fn validate(&self, point: Point) -> Result<(), OutcomeError> {
        // Error precedence is part of the handler protocol. Check the point
        // first for continuation and combined edits, the text first for blocks
        // and context-only responses.
        let proposal = || match point {
            Point::BeforeTool => Ok(()),
            Point::AfterTool
            | Point::SessionStart
            | Point::SessionEnd
            | Point::UserMessage
            | Point::Stop
            | Point::ScopeEnter
            | Point::ScopeClose => Err(OutcomeError::NoProposal),
        };
        let context = |text: &str| {
            if text.trim().is_empty() {
                Err(OutcomeError::BlankContext)
            } else {
                Ok(())
            }
        };
        match self {
            Self::Continue {} => Ok(()),
            Self::RequireContinuation { reason } => match point {
                Point::Stop if reason.trim().is_empty() => Err(OutcomeError::BlankContinuation),
                Point::Stop => Ok(()),
                Point::BeforeTool
                | Point::AfterTool
                | Point::SessionStart
                | Point::SessionEnd
                | Point::UserMessage
                | Point::ScopeEnter
                | Point::ScopeClose => Err(OutcomeError::NoStop),
            },
            Self::Block { reason } => {
                if reason.trim().is_empty() {
                    return Err(OutcomeError::BlankBlock);
                }
                proposal()
            }
            Self::ModifyInput { .. } => proposal(),
            Self::ModifyInputAndAddContext { text, .. } => {
                proposal()?;
                context(text)
            }
            Self::AddContext { text } => {
                context(text)?;
                match point {
                    Point::SessionEnd => Err(OutcomeError::SessionEnding),
                    Point::BeforeTool
                    | Point::AfterTool
                    | Point::SessionStart
                    | Point::UserMessage
                    | Point::Stop
                    | Point::ScopeEnter
                    | Point::ScopeClose => Ok(()),
                }
            }
        }
    }

    /// External text the engine redacts before recording a decision.
    /// Proposed arguments stay intact for schema and permission checks.
    pub fn message_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Continue {} | Self::ModifyInput { .. } => None,
            Self::Block { reason } | Self::RequireContinuation { reason } => Some(reason),
            Self::AddContext { text } | Self::ModifyInputAndAddContext { text, .. } => Some(text),
        }
    }

    /// Text to enqueue after validating this decision for `event`. A stop
    /// check with no allowance left is recorded without another message.
    #[must_use]
    pub fn context(&self, event: &Event) -> Option<&str> {
        match self {
            Self::Continue {} | Self::Block { .. } | Self::ModifyInput { .. } => None,
            Self::RequireContinuation { reason } => event.can_continue().then_some(reason),
            Self::AddContext { text } | Self::ModifyInputAndAddContext { text, .. } => Some(text),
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
    /// Returns why the run failed. The engine records the error's message, so
    /// leave credentials out of it. Return a failure of your own as
    /// [`HandlerError::Host`]. Failed pre-tool handlers withhold dispatch by
    /// default. Failures at observational points never undo the event.
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError>;
}

#[derive(Clone)]
struct Registration {
    point: Point,
    name: HandlerName,
    handler: Arc<dyn Handler>,
    filter: Option<crate::config::Selector>,
}

/// Ordered host registrations. No hooks are discovered or installed implicitly.
#[derive(Clone)]
pub struct Registry {
    handlers: Vec<Registration>,
    max_continuations: u32,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
            max_continuations: 1,
        }
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.handlers.iter().map(|r| (r.point, r.name.as_str())))
            .finish()
    }
}

impl Registry {
    /// Set the maximum number of extra turns per run, shared by every
    /// stop handler. The default is one. Zero allows observation only.
    #[must_use]
    pub fn with_max_continuations(mut self, maximum: u32) -> Self {
        self.max_continuations = maximum;
        self
    }

    /// How many extra turns both this registry and the remaining model
    /// invocation budget permit, including the proposed continuation.
    #[must_use]
    pub fn remaining_continuations(&self, used: u32, invocations_left: usize) -> u32 {
        self.max_continuations
            .saturating_sub(used)
            .min(u32::try_from(invocations_left).unwrap_or(u32::MAX))
    }

    /// Subscribe a handler to a point in registration order.
    ///
    /// # Errors
    /// Returns an error for blank or duplicate names at the same point.
    pub fn register(
        &mut self,
        point: Point,
        name: impl Into<String>,
        handler: Arc<dyn Handler>,
    ) -> Result<(), RegisterError> {
        self.register_when(point, HandlerName::new(name)?, handler, None)
    }

    pub(crate) fn register_when(
        &mut self,
        point: Point,
        name: HandlerName,
        handler: Arc<dyn Handler>,
        filter: Option<crate::config::Selector>,
    ) -> Result<(), RegisterError> {
        if self.matching(point).any(|(n, _)| n == &name) {
            return Err(RegisterError::Duplicate);
        }
        self.handlers.push(Registration {
            point,
            name,
            handler,
            filter,
        });
        Ok(())
    }

    /// No registrations at any point.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// All subscriptions at this point, before applying event filters.
    pub fn matching(
        &self,
        point: Point,
    ) -> impl Iterator<Item = (&HandlerName, &Arc<dyn Handler>)> {
        self.handlers
            .iter()
            .filter_map(move |r| (r.point == point).then_some((&r.name, &r.handler)))
    }

    /// Handlers to invoke, in registration order. Select before recording
    /// operations so a nonmatching Claude hook leaves no synthetic receipt.
    #[must_use]
    pub fn for_event(&self, event: &Event) -> Vec<(&HandlerName, &Arc<dyn Handler>)> {
        let mut selected = std::collections::BTreeSet::new();
        self.handlers
            .iter()
            .filter(|r| {
                r.point == event.point()
                    && r.filter
                        .as_ref()
                        .is_none_or(|f| f.select(event, &mut selected))
            })
            .map(|r| (&r.name, &r.handler))
            .collect()
    }
}

#[cfg(test)]
mod tests;
