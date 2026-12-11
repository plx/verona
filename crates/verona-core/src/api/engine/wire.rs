//! Exposes the same project engine and session handles on the wire (#286).

use async_trait::async_trait;
use futures::{
    StreamExt,
    stream::{self},
};
use verona_model::id::SessionId;
use verona_protocol::{
    command::ClientCommand,
    event::{ErrorInfo, ErrorKind, Rejection},
    wire::{
        Approvals, FeedItem, PendingApproval, Subscribe, Subscription, WireEngine, WireSession,
    },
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

    fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        let id = request.session;
        let active = super::lock(&self.sessions)
            .get(&id)
            .and_then(std::sync::Weak::upgrade)
            .map(|inner| SessionHandle { inner });
        let reader = if let Some(handle) = &active {
            handle.reader()
        } else {
            let store = &self.builder.store;
            let path = store.session_path(&id);
            if !path.try_exists().map_err(super::storage)? {
                return Err(ErrorInfo::new(
                    ErrorKind::UnknownSession,
                    format!("session {id} was not found"),
                ));
            }
            let journal = verona_store::journal::SqliteJournal::open_read_only(
                &path,
                &verona_store::schema::StoreOptions::default(),
            )
            .map_err(super::storage)?;
            let env = crate::session::SessionEnv::new(
                std::sync::Arc::new(journal),
                store.objects().clone(),
            );
            super::SessionReader::open(&env, id).map_err(super::storage)?
        };
        let events = reader
            .subscribe(request.after)
            .map_err(super::storage)?
            .map(|item| {
                item.map(Box::new)
                    .map(FeedItem::Event)
                    .map_err(super::storage)
            });
        let feed = if let Some(handle) = active.as_ref().filter(|_| approvals) {
            stream::select(events, approval_feed(id, handle.approvals())).boxed()
        } else {
            events.boxed()
        };
        Ok(Subscription { active, feed })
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
}

fn approval_feed(
    session: SessionId,
    questions: tokio::sync::watch::Receiver<Vec<verona_permissions::approval::ApprovalRequest>>,
) -> impl futures::Stream<Item = Result<FeedItem, ErrorInfo>> {
    stream::unfold(
        (questions, true),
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
    )
}
