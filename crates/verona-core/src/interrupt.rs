//! Interruption and user input during a running turn (#115).
//!
//! The loop remains the only writer. A sender receives its acknowledgement
//! after the command's journal append. Input entries are added between
//! complete provider protocol groups, including after reopening a session.

#[cfg(test)]
mod retirement;

use tokio::sync::{mpsc, oneshot};
use verona_content::item::Item;
use verona_model::apply::Payload;
use verona_model::control::{CancellationRequested, CancellationTarget};
use verona_model::id::{InvocationId, MessageId};
use verona_model::refs::{ActorRef, EventRef};
use verona_protocol::command::{ClientCommandId, Control};

use crate::controls::SettingsError;
use crate::r#loop::AgentLoop;
use crate::session::{EventDraft, Session, SessionError};

/// A command could not be committed.
#[derive(Debug, thiserror::Error)]
pub enum SteeringError {
    /// The associated run finished before it could accept this command.
    #[error("the run has ended")]
    RunEnded,
    /// The session refused or could not persist the command.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// The requested control could not be applied.
    #[error(transparent)]
    Control(#[from] SettingsError),
}

type Reply<T> = oneshot::Sender<Result<T, SteeringError>>;

/// Work serialized through the current session writer at a steering boundary.
pub(crate) struct WriterTask(Box<dyn FnOnce(&mut Session) + Send>);
impl std::fmt::Debug for WriterTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriterTask")
    }
}
#[derive(Debug)]
enum Action {
    Host(WriterTask),
    Message(std::sync::Arc<crate::inputs::Incoming>, Reply<MessageId>),
    Interrupt(Reply<EventRef>),
    SetControl(Control, Reply<EventRef>),
}

#[derive(Debug)]
struct Command {
    id: Option<ClientCommandId>,
    action: Action,
}

/// A cloneable input handle for one run. Obtain it before polling
/// [`AgentLoop::run`]. A handle from a finished run cannot affect its successor.
#[derive(Debug, Clone)]
pub struct Steering(mpsc::Sender<Command>);

impl Steering {
    /// Queues a user item. The returned ID identifies the durable receipt.
    ///
    /// # Errors
    ///
    /// If the run ended or the receipt could not be committed.
    pub async fn send(
        &self,
        item: Item,
        id: Option<ClientCommandId>,
    ) -> Result<MessageId, SteeringError> {
        self.send_input(
            std::sync::Arc::new(crate::inputs::Incoming::plain(item)),
            id,
        )
        .await
    }

    pub(crate) async fn send_input(
        &self,
        input: std::sync::Arc<crate::inputs::Incoming>,
        id: Option<ClientCommandId>,
    ) -> Result<MessageId, SteeringError> {
        self.request(id, |reply| Action::Message(input, reply))
            .await
    }

    /// Requests interruption. The return value identifies the journaled
    /// request. Await the run itself to observe completion of cleanup.
    ///
    /// # Errors
    ///
    /// If the run ended or the request could not be committed.
    pub async fn interrupt(&self, id: Option<ClientCommandId>) -> Result<EventRef, SteeringError> {
        self.request(id, Action::Interrupt).await
    }

    /// Applies a control to the running session.
    ///
    /// # Errors
    ///
    /// If the run ended or the control could not be committed.
    pub async fn set_control(
        &self,
        control: Control,
        id: Option<ClientCommandId>,
    ) -> Result<EventRef, SteeringError> {
        self.request(id, |reply| Action::SetControl(control, reply))
            .await
    }

    pub(crate) async fn with_writer<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Session) -> T + Send + 'static,
    ) -> Result<T, SteeringError> {
        let (tx, rx) = oneshot::channel();
        #[expect(
            clippy::map_err_ignore,
            reason = "a send fails only once the run has ended, and its error holds the command"
        )]
        self.0
            .send(Command {
                id: None,
                action: Action::Host(WriterTask(Box::new(move |s| {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "the send fails only when nobody waits for the answer any more"
                    )]
                    let _ = tx.send(f(s));
                }))),
            })
            .await
            .map_err(|_| SteeringError::RunEnded)?;
        self.acknowledgement(rx).await
    }

    async fn request<T>(
        &self,
        id: Option<ClientCommandId>,
        action: impl FnOnce(Reply<T>) -> Action,
    ) -> Result<T, SteeringError> {
        let (reply, response) = oneshot::channel();
        #[expect(
            clippy::map_err_ignore,
            reason = "a send fails only once the run has ended, and its error holds the command"
        )]
        self.0
            .send(Command {
                id,
                action: action(reply),
            })
            .await
            .map_err(|_| SteeringError::RunEnded)?;
        self.acknowledgement(response).await?
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "a reply fails only when its sender is gone, which means that the run has ended"
    )]
    async fn acknowledgement<T>(
        &self,
        mut response: oneshot::Receiver<T>,
    ) -> Result<T, SteeringError> {
        // A reserved send can land after RunInput's final drain. The queued
        // command then keeps its own reply sender alive. All actions reply
        // synchronously in apply(), so once the receiver is gone we can
        // check for a racing reply without waiting for other handles to drop.
        tokio::select! {
            reply = &mut response => reply.map_err(|_| SteeringError::RunEnded),
            () = self.0.closed() => response.try_recv().map_err(|_| SteeringError::RunEnded),
        }
    }
}

#[derive(Debug)]
pub(crate) struct RunInput {
    handle: Steering,
    commands: mpsc::Receiver<Command>,
    interrupted: bool,
    pub(crate) budget_timers: crate::budgets::timer::Timers,
    pub(crate) timer_failure: Option<crate::r#loop::LoopError>,
    pub(crate) budget_stop: Option<crate::budgets::BudgetStop>,
}

impl Default for RunInput {
    fn default() -> Self {
        let (sender, commands) = mpsc::channel(64);
        Self {
            handle: Steering(sender),
            commands,
            interrupted: false,
            budget_timers: crate::budgets::timer::Timers::default(),
            timer_failure: None,
            budget_stop: None,
        }
    }
}

impl AgentLoop {
    /// Gets a steering handle for the upcoming run.
    #[must_use]
    pub fn steering(&self) -> Steering {
        self.steering.handle.clone()
    }
}

/// How one step of a wait ended.
pub(crate) enum Waited<T> {
    /// The future finished.
    Done(T),
    /// A command was applied. The caller can wait again.
    Command,
}

impl RunInput {
    pub(crate) fn stop_for_budget(&mut self, reason: crate::budgets::BudgetStop) {
        self.interrupted = true;
        self.budget_stop = Some(reason);
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.interrupted
    }

    fn tick_budget(&mut self, session: &mut Session) {
        if self.interrupted {
            return;
        }
        match self.budget_timers.tick(session) {
            Ok(Some(reason)) => self.stop_for_budget(reason),
            Ok(None) => {}
            Err(error) => {
                self.interrupted = true;
                self.timer_failure = Some(error);
            }
        }
    }

    pub(crate) fn drain(&mut self, session: &mut Session, invocation: Option<InvocationId>) {
        self.tick_budget(session);
        // Bound one drain so producers cannot starve the work they steer.
        for _ in 0..self.commands.max_capacity() {
            let Ok(command) = self.commands.try_recv() else {
                break;
            };
            self.apply(session, invocation, command);
        }
    }

    /// Drive an interruptible wait without holding a second journal writer.
    pub(crate) async fn wait<T>(
        &mut self,
        session: &mut Session,
        invocation: Option<InvocationId>,
        future: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::pin!(future);
        loop {
            if let Waited::Done(value) = self.step(session, invocation, &mut future).await? {
                return Some(value);
            }
        }
    }

    /// As [`Self::wait`], but also returns after a command, so that the caller
    /// can look at what it changed.
    pub(crate) async fn step<T>(
        &mut self,
        session: &mut Session,
        invocation: Option<InvocationId>,
        mut future: impl Future<Output = T> + Unpin,
    ) -> Option<Waited<T>> {
        loop {
            self.tick_budget(session);
            if self.interrupted {
                return None;
            }
            tokio::select! {
                () = self.budget_timers.wait() => {},
                Some(command) = self.commands.recv() => {
                    self.apply(session, invocation, command);
                    return (!self.interrupted).then_some(Waited::Command);
                }
                value = &mut future => return Some(Waited::Done(value)),
            }
        }
    }

    /// While cooperative tools wind down, additional input can still be received.
    pub(crate) async fn cleanup<T>(
        &mut self,
        session: &mut Session,
        invocation: InvocationId,
        future: impl Future<Output = T>,
    ) -> T {
        tokio::pin!(future);
        loop {
            tokio::select! {
                Some(command) = self.commands.recv() => self.apply(session, Some(invocation), command),
                value = &mut future => return value,
            }
        }
    }

    fn apply(&mut self, session: &mut Session, invocation: Option<InvocationId>, command: Command) {
        let apply = |session: &mut Session| match command.action {
            Action::Host(task) => (task.0)(session),
            Action::Message(item, reply) => {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the send fails only when nobody waits for the answer any more"
                )]
                let _ = reply.send(session.queue_input(&item).map_err(Into::into));
            }
            Action::SetControl(control, reply) => {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the send fails only when nobody waits for the answer any more"
                )]
                let _ = reply.send(session.set_control(control).map_err(Into::into));
            }
            Action::Interrupt(reply) => {
                let event = session.next_id();
                let result = session.commit(vec![EventDraft::new(
                    event,
                    ActorRef::User,
                    Payload::CancellationRequested(CancellationRequested {
                        target: invocation
                            .map(|invocation_id| CancellationTarget::Invocation { invocation_id }),
                        reason_ref: None,
                    }),
                )]);
                self.interrupted |= result.is_ok();
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the send fails only when nobody waits for the answer any more"
                )]
                let _ = reply.send(result.map(|rows| rows[0]).map_err(Into::into));
            }
        };
        if let Some(id) = command.id {
            session.with_command(&id, apply);
        } else {
            apply(session);
        }
    }
}

impl AgentLoop {
    /// Preserve completed calls from an interrupted stream without running
    /// them. The assistant item and all answers become visible together. The
    /// item holds every finished block, and unfinished blocks remain in the
    /// invocation's immutable partial output.
    pub(crate) fn balance_interrupted_calls(
        &mut self,
        input: &verona_model::invocation::InvocationInput,
        partial: &verona_provider::event::DecodedResponse,
        cause: EventRef,
    ) -> Result<Vec<verona_model::id::OperationId>, crate::r#loop::LoopError> {
        use verona_content::block::ToolResultBlock;
        use verona_model::entry::EntryBody;
        use verona_model::operation::{OperationRecord, OperationSettled};
        use verona_model::refs::SourceRef;
        use verona_model::transition::{Append, NewEntry, append};
        use verona_tools::result::ToolError;

        let invocation_id = input.invocation_id;
        let output = finished_output(partial);
        if output.tool_calls().next().is_none() {
            return Ok(Vec::new());
        }
        let group = self.session.next_id();
        let attribution = self.attribution(invocation_id, None)?;
        let entry = |item: &Item, source| -> Result<_, SessionError> {
            Ok(NewEntry::new(
                self.session.next_id(),
                EntryBody::Content {
                    content_ref: self.session.put_json(item)?,
                    source_refs: vec![source],
                    origin_attempt_id: attribution.attempt_id,
                    protocol_group_id: Some(group),
                },
            ))
        };
        let mut added = vec![entry(&output, SourceRef::Invocation { invocation_id })?];
        let mut operations = Vec::new();
        let mut drafts = Vec::new();
        let mut causes = Vec::new();
        let error = ToolError::Cancelled.into_result();
        let result_ref = self.session.put_json(&error)?;
        for call in output.tool_calls() {
            let id = self.session.next_id();
            operations.push(id);
            let requested = self.session.next_id();
            let cancelled = self.session.next_id();
            let record = OperationRecord::requested(
                id,
                self.session.id(),
                attribution.attempt_id,
                Some(invocation_id),
                self.session.put_json(call)?,
            );
            let owner = self.attribution(invocation_id, Some(id))?;
            drafts.push(
                EventDraft::new(
                    requested,
                    ActorRef::Harness,
                    Payload::OperationRequested(record),
                )
                .caused_by(cause)
                .attributed(owner.clone()),
            );
            drafts.push(
                EventDraft::new(
                    cancelled,
                    ActorRef::Harness,
                    Payload::OperationCancelled(OperationSettled {
                        operation_id: id,
                        result_ref: Some(result_ref),
                    }),
                )
                .caused_by(self.session.event_ref(requested))
                .attributed(owner),
            );
            causes.push(self.session.event_ref(cancelled));
            let result =
                ToolResultBlock::error(call.id.clone(), crate::r#loop::result_blocks(&error));
            added.push(entry(
                &Item::user(vec![result.into()]),
                SourceRef::Operation { operation_id: id },
            )?);
        }
        let committed = self.session.next_id();
        let transition = append(
            self.session.state(),
            Append {
                expected_head: Some(input.context_revision_id),
                revision_id: self.session.next_id(),
                added,
                defined_by: self.session.event_ref(committed),
            },
        )?;
        let mut draft = EventDraft::new(
            committed,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(transition)),
        )
        .attributed(attribution);
        draft.caused_by = causes;
        drafts.push(draft);
        self.session.commit(drafts)?;
        Ok(operations)
    }
}

/// Every finished block of an interrupted answer, in its order.
///
/// A provider can require its own blocks back as it sent them, such as the
/// thinking of a turn with tool calls. The adapter decides whether a block can
/// still be sent, and records what it leaves out. So this also keeps a server
/// tool call whose result had not arrived.
fn finished_output(partial: &verona_provider::event::DecodedResponse) -> Item {
    use verona_content::block::ContentBlock;
    let blocks = verona_types::BlockIndex::all()
        .zip(&partial.blocks)
        .filter(|(index, _)| !partial.incomplete.contains(index))
        .map(|(_, block)| match block {
            // A finished answer keeps all of these too. No arm is a wildcard,
            // so that a new kind of block needs a decision here.
            ContentBlock::Text(_)
            | ContentBlock::Reasoning(_)
            | ContentBlock::ToolCall(_)
            | ContentBlock::ToolResult(_)
            | ContentBlock::Image(_)
            | ContentBlock::Document(_)
            | ContentBlock::ServerToolCall(_)
            | ContentBlock::ServerToolResult(_)
            | ContentBlock::Opaque(_) => block.clone(),
        });
    Item::assistant(blocks.collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use verona_content::block::{
        ContentBlock, DocumentBlock, ImageBlock, MediaSource, OpaqueBlock, ReasoningBlock,
        ServerToolCallBlock, ServerToolResultBlock, ToolCallBlock, ToolResultBlock,
    };
    use verona_provider::event::DecodedResponse;
    use verona_types::BlockIndex;

    use super::*;

    #[test]
    fn every_finished_block_of_an_interrupted_answer_is_kept_in_order() {
        let source = MediaSource::Url {
            url: "https://example.org/figure".into(),
        };
        let finished: Vec<ContentBlock> = vec![
            ReasoningBlock::default().into(),
            OpaqueBlock::new("anthropic", json!({"type":"redacted_thinking"})).into(),
            ServerToolCallBlock {
                provider: "anthropic".into(),
                id: "srvtoolu_1".into(),
                name: "web_search".into(),
                input: json!({}),
                caller: None,
            }
            .into(),
            ServerToolResultBlock {
                provider: "anthropic".into(),
                call_id: "srvtoolu_1".into(),
                result_type: "web_search_tool_result".into(),
                content: json!([]),
                caller: None,
            }
            .into(),
            ContentBlock::text("Found it."),
            ToolCallBlock::new("toolu_1", "read", json!({})).into(),
            ToolResultBlock::new("toolu_1", Vec::new()).into(),
            ImageBlock {
                source: source.clone(),
            }
            .into(),
            DocumentBlock {
                source,
                title: None,
                context: None,
                enable_citations: false,
            }
            .into(),
        ];
        // An unfinished block can stand before a finished one.
        let mut blocks = finished.clone();
        blocks.insert(0, ContentBlock::text("Unfin"));
        blocks.push(ToolCallBlock::new("toolu_2", "read", json!({})).into());
        let partial = DecodedResponse {
            incomplete: vec![BlockIndex::FIRST, BlockIndex::new(10)],
            blocks,
            ..DecodedResponse::default()
        };
        assert_eq!(finished_output(&partial), Item::assistant(finished));
    }
}
