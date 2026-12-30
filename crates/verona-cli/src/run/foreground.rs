//! One foreground writer for the terminal client (#1634, #1644, #1645).
//!
//! The host gives [`Foreground::open`] its own engine and drives one
//! [`Foreground::turn`] future to completion on the CLI runtime. Keep polling
//! it while handling input. The callback receives the receipt first, then
//! live previews, durable rows and *replacement* decision lists. It should
//! only update host state. Escape and bound display text before rendering.
//!
//! Request a fresh [`Foreground::controls`] before each turn. Control
//! commands have their own receipts and share the same session handle.
//! Keep the future alive even when cancelling during acceptance.
//! Losing the feed during accepted work suspends the owned engine before
//! returning the error. Always await [`Foreground::close`] on exit, too.
//! Never share this engine with another host.

use anyhow::{Context, Result, bail, ensure};
use futures::{
    StreamExt,
    stream::{BoxStream, FuturesUnordered},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use verona_core::{
    api::{ApiError, Engine, SessionHandle, SessionReader},
    r#loop::LoopStop,
};
use verona_model::id::{Seq, SessionId};
use verona_permissions::approval::ApprovalRequest;
use verona_protocol::{
    command::{ApprovalAnswer, ClientCommand, ClientCommandId, Command, InputPart},
    event::{
        ClientEvent, Cursor, Durable, DurableEvent, EndReason, Ephemeral, EphemeralEvent,
        ErrorInfo, ErrorKind, InvocationOutcome,
    },
    wire::PendingQuestion,
};

use super::{Opening, RunInput};

pub(crate) struct Foreground {
    engine: Engine,
    handle: SessionHandle,
    approvals: watch::Receiver<Vec<ApprovalRequest>>,
    questions: watch::Receiver<Vec<PendingQuestion>>,
    controls: Option<mpsc::Receiver<ClientCommand>>,
    interrupt: CancellationToken,
    cursor: Cursor,
    // A dropped submit future can still take effect. Do not accept more
    // input after an abandoned turn or a failed read.
    pending: Option<ClientCommandId>,
    // Report an emergency suspend failure on the normal close path. The UI
    // redacts the original read error and a second suspend can succeed.
    suspended: Option<Result<(), ErrorInfo>>,
}

pub(crate) enum Update {
    Accepted(ClientCommandId),
    Preview(EphemeralEvent),
    Committed(Box<DurableEvent>),
    Approvals(Vec<ApprovalRequest>),
    Questions(Vec<PendingQuestion>),
    Answered(ClientCommandId, Result<(), ErrorKind>),
}

/// One UI, one session, one turn. A stale sender cannot reach the next
/// turn even if both questions name the same tool.
pub(crate) struct Controls {
    session: SessionId,
    sender: mpsc::Sender<ClientCommand>,
    interrupt: CancellationToken,
}

impl Controls {
    /// Retire this turn's sender. The stop has its own slot even while an
    /// answer waits for acknowledgement or the prompt awaits acceptance.
    pub(crate) fn interrupt(self) {
        self.interrupt.cancel();
    }

    pub(crate) fn answer(&self, command: Command) -> Result<ClientCommandId, ErrorKind> {
        match &command {
            Command::AnswerApproval {
                session,
                answer: ApprovalAnswer::AllowOnce | ApprovalAnswer::Deny { .. },
                ..
            }
            | Command::AnswerQuestion { session, .. }
                if *session == self.session => {}
            _ => return Err(ErrorKind::InvalidCommand),
        }
        let command = super::command(command);
        let id = command.id.clone();
        match self.sender.try_send(command) {
            Ok(()) => Ok(id),
            // Both errors retain the private response. A late or duplicate
            // answer must be discarded and the current request checked.
            Err(_) => Err(ErrorKind::InvalidCommand),
        }
    }
}

async fn answer(handle: &SessionHandle, command: ClientCommand) -> Update {
    let id = command.id.clone();
    // A rejection can quote the answer. Expose its category only.
    let result = handle.submit(command).await.map_err(|e| e.error.kind);
    Update::Answered(id, result)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Settlement {
    /// Last processed durable client event. Some journal rows have no event.
    pub(crate) cursor: Cursor,
    /// Refresh the Inspector through this position even after a failed turn.
    pub(crate) head: Seq,
    pub(crate) outcome: Outcome,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Rejected(ErrorKind),
    /// An old receipt without new work. The writer's last outcome might
    /// belong to a different prompt.
    Repeated,
    Stopped(LoopStop),
    Failed(ErrorKind),
}

/// Arm the interrupt only *after* the prompt's receipt. An earlier interrupt
/// can pass an unaccepted message and leave the resulting turn running.
/// The outer select keeps consuming the feed and both watches throughout.
async fn wait(handle: &SessionHandle, interrupt: &CancellationToken) -> Result<Outcome> {
    let result = tokio::select! {
        settled = handle.wait_idle_for_client() => settled,
        () = interrupt.cancelled() => {
            let stop = super::command(Command::Interrupt { session: handle.id() });
            if let Err(error) = handle.submit(stop).await
                && error.error.kind != ErrorKind::InvalidCommand
            {
                // Details can quote private data. InvalidCommand means the
                // writer was already idle, so trust its actual outcome.
                bail!("foreground interrupt rejected ({:?})", error.error.kind);
            }
            handle.wait_idle_for_client().await
        }
    };
    Ok(match result {
        Ok(Some(run)) => Outcome::Stopped(run.stop),
        Ok(None) => Outcome::Repeated,
        Err(error) => Outcome::Failed(error.kind),
    })
}

/// A failed suspend prevents another live open. Only its kind may reach
/// the terminal, even if the earlier open also had a private cause (#1646).
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("could not suspend foreground sessions ({0:?})")]
pub(crate) struct SuspendFailure(ErrorKind);

/// Preserve an earlier failure and report a failed suspend as well. Its
/// raw message can contain private paths or output from a child session.
pub(crate) fn after_close<T>(result: Result<T>, closed: Result<(), ErrorInfo>) -> Result<T> {
    let Err(error) = closed else {
        return result;
    };
    let failure = SuspendFailure(error.kind);
    Err(match result {
        Ok(_) => failure.into(),
        Err(earlier) => earlier.context(failure),
    })
}

impl Foreground {
    pub(crate) async fn open(engine: Engine, opening: Opening) -> Result<Self> {
        let (handle, after) = match super::open(&engine, opening).await {
            Ok(opened) => opened,
            Err(error) => return after_close(Err(error), engine.suspend().await),
        };
        Ok(Self {
            engine,
            cursor: Cursor::after(handle.id(), after),
            approvals: handle.approvals(),
            // Keeping this receiver alive enables interactive questions.
            questions: handle.questions(),
            controls: None,
            interrupt: CancellationToken::new(),
            handle,
            pending: None,
            suspended: None,
        })
    }

    /// Journal access for the Inspector without cloning the writer.
    pub(crate) fn reader(&self) -> SessionReader {
        self.handle.reader()
    }

    pub(crate) fn cursor(&self) -> Cursor {
        self.cursor
    }

    pub(crate) fn controls(&mut self) -> Controls {
        let (sender, receiver) = mpsc::channel(1);
        self.controls = Some(receiver);
        self.interrupt = CancellationToken::new();
        Controls {
            sender,
            session: self.handle.id(),
            interrupt: self.interrupt.clone(),
        }
    }

    /// The caller chooses one stable id per deliberate send. Never resubmit
    /// on an error. Store and subscription errors stay with the host.
    pub(crate) async fn turn(
        &mut self,
        id: ClientCommandId,
        text: String,
        emit: impl FnMut(Update) + Send,
    ) -> Result<Settlement> {
        ensure!(self.pending.is_none(), "foreground turn has not settled");
        // A fresh subscription discards any previews left in the old feed
        // after idle won the race. Attach before the writer can emit a delta.
        let feed = self.reader().subscribe(self.cursor.last()).await?;
        self.submit_on_feed(id, text, feed, emit).await
    }

    async fn submit_on_feed(
        &mut self,
        id: ClientCommandId,
        text: String,
        mut feed: BoxStream<'static, Result<ClientEvent, ApiError>>,
        mut emit: impl FnMut(Update) + Send,
    ) -> Result<Settlement> {
        let mut controls = self.controls.take();
        let interrupt = std::mem::take(&mut self.interrupt);
        let reader = self.reader();
        let input = RunInput::Message(vec![InputPart::text(text)]);
        let command = ClientCommand::new(id.clone(), input.into_command(self.handle.id()));
        self.pending = Some(id.clone());

        let mut received = false;
        let mut publish = |update: Update| {
            if let Update::Committed(row) = &update
                && row.command.as_ref() == Some(&id)
                && matches!(row.event, Durable::MessageReceived { .. })
            {
                received = true;
            }
            emit(update);
        };

        let outcome = if let Err(rejected) = self.handle.submit(command).await {
            // Command and provider errors can echo arbitrary input. Only
            // the typed category crosses this boundary, also on replay.
            Outcome::Rejected(rejected.error.kind)
        } else {
            publish(Update::Accepted(id.clone()));
            self.decisions(&mut publish);
            let mut replies = FuturesUnordered::new();
            let result = async {
                let idle = wait(&self.handle, &interrupt);
                tokio::pin!(idle);
                loop {
                    tokio::select! {
                        result = &mut idle => break result,
                        Some(command) = async { controls.as_mut()?.recv().await }, if replies.is_empty() => {
                            if !interrupt.is_cancelled() {
                                replies.push(answer(&self.handle, command));
                            }
                        }
                        Some(reply) = replies.next() => publish(reply),
                        item = feed.next() => {
                            let event = item.context("foreground subscription closed")??;
                            deliver(&reader, &mut self.cursor, event, &mut publish).await?;
                        }
                        changed = self.approvals.changed() => {
                            changed?;
                            publish(Update::Approvals(snapshot(&mut self.approvals)));
                        }
                        changed = self.questions.changed() => {
                            changed?;
                            publish(Update::Questions(snapshot(&mut self.questions)));
                        }
                    }
                }
            }.await;
            if result.is_err() {
                // A lost subscription does not stop accepted work. Retire
                // input and settle this writer and its children before the
                // UI can leave the failed turn unattended.
                drop(controls);
                self.suspended = Some(self.engine.suspend().await);
            }
            // An answer can release the last pending call before its own
            // acknowledgement arrives. Observe every started submission.
            while let Some(reply) = replies.next().await {
                publish(reply);
            }
            result?
        };

        // Idle can arrive before the subscription's final batch. Take a
        // single frontier and fill just the unseen suffix up to it.
        let after = self.cursor.last();
        let (head, tail) = reader
            .offload(move |reader| {
                let head = reader.head()?;
                Ok::<_, ApiError>((head, reader.transcript(after, head)?))
            })
            .await?;
        for event in tail {
            deliver(&reader, &mut self.cursor, event, &mut publish).await?;
        }
        // Do not leave a stale prompt if idle beat its withdrawal.
        self.decisions(&mut publish);
        self.pending = None;
        Ok(Settlement {
            cursor: self.cursor,
            head,
            outcome: if received || matches!(outcome, Outcome::Rejected(_)) {
                outcome
            } else {
                Outcome::Repeated
            },
        })
    }

    fn decisions(&mut self, publish: &mut impl FnMut(Update)) {
        publish(Update::Approvals(snapshot(&mut self.approvals)));
        publish(Update::Questions(snapshot(&mut self.questions)));
    }

    pub(crate) async fn close(self) -> Result<(), ErrorInfo> {
        match self.suspended {
            Some(result) => result,
            None => self.engine.suspend().await,
        }
    }
}

// Release the watch lock before calling host code.
fn snapshot<T: Clone>(receiver: &mut watch::Receiver<Vec<T>>) -> Vec<T> {
    receiver.borrow_and_update().clone()
}

async fn deliver(
    reader: &SessionReader,
    cursor: &mut Cursor,
    event: ClientEvent,
    publish: &mut impl FnMut(Update),
) -> Result<()> {
    use verona_protocol::event::OutputPart;

    if !cursor.observe(&event) {
        return Ok(());
    }
    match event {
        ClientEvent::Durable(mut row) => {
            if let Durable::InvocationFinished {
                invocation, output, ..
            } = &mut row.event
                && output
                    .iter()
                    .any(|part| matches!(part, OutputPart::Text { .. }))
            {
                let (seq, id, invocation) = (row.seq, row.id, *invocation);
                // As in run, a local tool request is intermediate. An
                // internal handoff can look exactly like a final answer.
                // Filter only this presentation copy, never the journal.
                if output
                    .iter()
                    .any(|part| matches!(part, OutputPart::ToolCall { .. }))
                    || !reader
                        .offload(move |r| super::visible_invocation(r, seq, id, invocation))
                        .await?
                {
                    output.retain(|part| !matches!(part, OutputPart::Text { .. }));
                }
            }
            if let Durable::InvocationFinished {
                outcome: InvocationOutcome::Failed { error },
                ..
            }
            | Durable::SessionEnded {
                reason: EndReason::Failed { error },
            } = &mut row.event
            {
                // Provider messages and request ids are unbounded and can
                // quote secrets. Leave the stored event untouched.
                *error = ErrorInfo::new(error.kind, "request failed");
            }
            publish(Update::Committed(Box::new(row)));
        }
        ClientEvent::Ephemeral(mut preview) => {
            if let Ephemeral::Error { error } = &mut preview.event {
                *error = ErrorInfo::new(error.kind, "request failed");
            }
            publish(Update::Preview(preview));
        }
        // Only submit can return a rejection, never a reader subscription.
        ClientEvent::Rejected(_) => bail!("unexpected rejection in session history"),
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
