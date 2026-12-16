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

#[async_trait]
impl WireEngine for Engine {
    type Session = SessionHandle;

    fn interactive_questions(&self) -> bool {
        true
    }

    fn interactive_approvals(&self) -> bool {
        self.builder.interactive
    }

    async fn open(&self, command: ClientCommand) -> Result<SessionHandle, Rejection> {
        self.open(command).await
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
        let Some(handle) = active.as_ref() else {
            return Self::replay(self.builder.store.dir(), request);
        };
        let events = event_feed(&handle.reader(), request)?;
        let feed = if approvals {
            stream::select(events, approval_feed(id, handle.approvals())).boxed()
        } else {
            events
        };
        Ok(Subscription { active, feed })
    }
}

impl Engine {
    /// Replays a project session without a writer, credentials, or initialized engine.
    ///
    /// # Errors
    ///
    /// Returns a read error if the session or its durable history is unavailable.
    pub fn replay(
        project_dir: &std::path::Path,
        request: Subscribe,
    ) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        let id = request.session;
        let path = project_dir.join(verona_store::layout::session_file(&id));
        if !path.try_exists().map_err(super::storage)? {
            return Err(ErrorInfo::new(
                ErrorKind::UnknownSession,
                format!("session {id} was not found"),
            ));
        }
        let db = verona_store::journal::SqliteJournal::open_read_only(
            &path,
            &verona_store::schema::StoreOptions::default(),
        )
        .map_err(super::storage)?;
        let objects = verona_store::objects::FsObjectStore::existing(
            project_dir.join(verona_store::layout::OBJECTS_DIR),
        );
        let env =
            crate::session::SessionEnv::new(std::sync::Arc::new(db), std::sync::Arc::new(objects));
        let reader = super::SessionReader::open(&env, id).map_err(super::storage)?;
        Ok(Subscription {
            active: None,
            feed: event_feed(&reader, request)?,
        })
    }
}

fn event_feed(
    reader: &super::SessionReader,
    request: Subscribe,
) -> Result<futures::stream::BoxStream<'static, Result<FeedItem, ErrorInfo>>, ErrorInfo> {
    Ok(reader
        .subscribe_frames(request.after)
        .map_err(super::storage)?
        .map(|item| {
            item.map(|frame| match frame {
                crate::api::CursorUpdate::Event(event) => FeedItem::Event(event),
                crate::api::CursorUpdate::PreviewGap => FeedItem::PreviewGap,
            })
            .map_err(super::storage)
        })
        .boxed())
}

#[async_trait]
impl WireSession for SessionHandle {
    fn id(&self) -> SessionId {
        self.id()
    }

    fn questions(
        &self,
    ) -> Option<futures::stream::BoxStream<'static, verona_protocol::wire::Questions>> {
        let session = self.id();
        let receiver = SessionHandle::questions(self);
        Some(
            stream::unfold(
                (receiver, true),
                move |(mut receiver, initial)| async move {
                    if !initial && receiver.changed().await.is_err() {
                        return None;
                    }
                    let pending = receiver.borrow_and_update().clone();
                    Some((
                        verona_protocol::wire::Questions { session, pending },
                        (receiver, false),
                    ))
                },
            )
            .boxed(),
        )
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
