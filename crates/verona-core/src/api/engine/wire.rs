//! Exposes the same project engine and session handles on the wire (#286).

use async_trait::async_trait;
use futures::{StreamExt, stream};
use verona_model::id::SessionId;
use verona_protocol::{
    command::ClientCommand,
    event::{ErrorInfo, ErrorKind, Rejection},
    wire::{
        Approvals, FeedItem, PendingApproval, Subscribe, Subscription, WireEngine, WireSession,
    },
};

use super::{Engine, SessionHandle};
use crate::api::ApiError;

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

    async fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        let id = request.session;
        let active = self.active(id);
        let Some(handle) = active.as_ref() else {
            return Self::replay(self.builder.store.dir(), request).await;
        };
        let events = event_feed(&handle.reader(), request).await?;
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
    /// Opens and reads the journal on the blocking pool.
    ///
    /// # Errors
    ///
    /// Returns a read error if the session or its durable history is unavailable.
    pub async fn replay(
        project_dir: &std::path::Path,
        request: Subscribe,
    ) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        let (project_dir, id) = (project_dir.to_owned(), request.session);
        let reader = super::blocking::run("the session replay", move || {
            Self::closed_reader(&project_dir, id)
        })
        .await??;
        Ok(Subscription {
            active: None,
            feed: event_feed(&reader, request).await?,
        })
    }

    /// Opens a session's journal read-only, which blocks.
    fn closed_reader(
        project_dir: &std::path::Path,
        id: SessionId,
    ) -> Result<super::SessionReader, ErrorInfo> {
        crate::api::assert_blocking_allowed();
        let refused = |error: ApiError| match error {
            ApiError::Missing(_) => ErrorInfo::new(ErrorKind::UnknownSession, error.to_string()),
            other => super::unreadable(id, &other),
        };
        let path = project_dir.join(verona_store::layout::session_file(&id));
        let exists = path
            .try_exists()
            .map_err(|e| super::unreadable(id, &verona_store::journal::JournalError::Check(e)))?;
        if !exists {
            return Err(ErrorInfo::new(
                ErrorKind::UnknownSession,
                format!("session {id} was not found"),
            ));
        }
        let db = verona_store::journal::SqliteJournal::open_if_created(
            &path,
            &verona_store::schema::StoreOptions::default(),
        )
        .map_err(ApiError::from)
        .and_then(|db| db.ok_or(ApiError::Missing(id)))
        .map_err(refused)?;
        let objects = verona_store::objects::FsObjectStore::existing(
            verona_store::layout::objects_dir(project_dir),
        );
        let env =
            crate::session::SessionEnv::new(std::sync::Arc::new(db), std::sync::Arc::new(objects));
        super::SessionReader::open(&env, id).map_err(refused)
    }
}

async fn event_feed(
    reader: &super::SessionReader,
    request: Subscribe,
) -> Result<stream::BoxStream<'static, Result<FeedItem, ErrorInfo>>, ErrorInfo> {
    let unreadable = move |error: ApiError| super::unreadable(request.session, &error);
    Ok(reader
        .subscribe_frames(request.after)
        .await
        .map_err(unreadable)?
        .map(move |item| {
            item.map(|frame| match frame {
                crate::api::CursorUpdate::Event(event) => FeedItem::Event(event),
                crate::api::CursorUpdate::PreviewGap => FeedItem::PreviewGap,
            })
            .map_err(unreadable)
        })
        .boxed())
}

#[async_trait]
impl WireSession for SessionHandle {
    fn id(&self) -> SessionId {
        self.id()
    }

    fn questions(&self) -> Option<stream::BoxStream<'static, verona_protocol::wire::Questions>> {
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
