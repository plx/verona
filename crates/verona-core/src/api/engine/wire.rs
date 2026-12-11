//! Exposes the same project engine and session handles on the wire (#286).

use async_trait::async_trait;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use verona_model::id::{Seq, SessionId};
use verona_protocol::{
    command::ClientCommand,
    event::{ErrorInfo, ErrorKind, Rejection},
    wire::{Approvals, FeedItem, PendingApproval, WireEngine, WireSession},
};

use super::{Engine, SessionHandle};

impl WireEngine for Engine {
    type Session = SessionHandle;

    fn interactive_approvals(&self) -> bool {
        self.builder.interactive
    }

    fn open(&self, command: ClientCommand) -> Result<SessionHandle, Rejection> {
        self.open(command)
    }
}

#[async_trait]
impl WireSession for SessionHandle {
    fn id(&self) -> SessionId {
        self.id()
    }

    async fn submit(&self, command: ClientCommand) -> Result<(), Rejection> {
        self.submit(command).await
    }

    fn subscribe(
        &self,
        after: Seq,
        approvals: bool,
    ) -> Result<BoxStream<'static, Result<FeedItem, ErrorInfo>>, ErrorInfo> {
        let storage =
            |error: super::super::ApiError| ErrorInfo::new(ErrorKind::Storage, error.to_string());
        let events = self
            .reader()
            .subscribe(after)
            .map_err(storage)?
            .map(move |item| item.map(Box::new).map(FeedItem::Event).map_err(storage));
        if !approvals {
            return Ok(events.boxed());
        }
        let session = self.id();
        let snapshots = stream::unfold(
            (self.approvals(), true),
            move |(mut questions, initial)| async move {
                if !initial && questions.changed().await.is_err() {
                    return None;
                }
                let pending = questions
                    .borrow_and_update()
                    .iter()
                    .map(|question| PendingApproval {
                        approval: question.id.as_str().into(),
                        tool: question.tool.clone(),
                        summary: question.summary.clone(),
                        explanation: question.explanation.clone(),
                        suggested_rule: question.suggested_rule.as_ref().map(ToString::to_string),
                    })
                    .collect();
                Some((
                    Ok(FeedItem::Approvals(Approvals { session, pending })),
                    (questions, false),
                ))
            },
        );
        Ok(stream::select(events, snapshots).boxed())
    }
}
