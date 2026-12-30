//! Prompt turns, streaming notifications, cancellation and permission answers (#287, #1455).
use super::wire::Result;
use super::{Peer, Project, SessionHost, command, engine_error, events::Events, invalid};
use futures::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
    sync::PoisonError,
    task::{Context, Poll},
};
use verona_protocol::{
    command::{ApprovalAnswer, Command, InputPart, LineRange},
    event::{ApprovalId, ErrorKind},
    wire::{FeedItem, PendingApproval, Subscribe, WireSession},
};
use verona_types::MediaType;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Prompt {
    session_id: String,
    prompt: Vec<Input>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Input {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime: String,
    },
    ResourceLink {
        uri: String,
    },
    #[serde(other)]
    Unsupported,
}

struct PromptLease(std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>);
impl Drop for PromptLease {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// The editor dialogs a turn is waiting on, keyed by the approval each asks
/// about. Dropping a dialog's future cancels an unanswered editor request.
struct Dialogs<F>(BTreeMap<ApprovalId, Pin<Box<F>>>);

impl<F: Future<Output = Result<()>>> Dialogs<F> {
    fn new() -> Self {
        Self(BTreeMap::new())
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn insert(&mut self, approval: ApprovalId, dialog: F) {
        self.0.insert(approval, Box::pin(dialog));
    }

    /// Drops the dialogs whose question the snapshot no longer lists.
    fn retain(&mut self, pending: &[PendingApproval]) {
        self.0.retain(|approval, _| {
            pending
                .iter()
                .any(|question| question.approval == *approval)
        });
    }
}

impl<F: Future<Output = Result<()>>> Stream for Dialogs<F> {
    type Item = Result<()>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<()>>> {
        let dialogs = &mut self.get_mut().0;
        if dialogs.is_empty() {
            return Poll::Ready(None);
        }
        let settled =
            dialogs
                .iter_mut()
                .find_map(|(approval, dialog)| match dialog.as_mut().poll(cx) {
                    Poll::Ready(result) => Some((approval.clone(), result)),
                    Poll::Pending => None,
                });
        match settled {
            Some((approval, result)) => {
                dialogs.remove(&approval);
                Poll::Ready(Some(result))
            }
            None => Poll::Pending,
        }
    }
}

pub(super) struct Turn<S> {
    handle: S,
    _guard: PromptLease,
    cancelled: tokio::sync::watch::Receiver<bool>,
    parts: Vec<InputPart>,
}

impl<H: SessionHost> Project<H> {
    /// Claims the session's prompt slot in receive order. This runs on the
    /// connection's reader, so it reads no journal: [`Self::finish_prompt`]
    /// reads the start position.
    pub(super) fn reserve_prompt(&self, request: Prompt) -> Result<Turn<H::Session>> {
        let session = self.get(&request.session_id)?;
        let handle = &session.handle;
        let (signal, cancelled) = tokio::sync::watch::channel(false);
        let mut active = session
            .active_prompt
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if active.is_some() {
            return Err(invalid("a prompt is already active"));
        }
        *active = Some(signal);
        drop(active);
        let guard = PromptLease(std::sync::Arc::clone(&session.active_prompt));
        let parts = request
            .prompt
            .into_iter()
            .map(input)
            .collect::<Result<Vec<_>>>()?;
        Ok(Turn {
            handle: handle.clone(),
            _guard: guard,
            cancelled,
            parts,
        })
    }

    pub(super) async fn finish_prompt(&self, turn: Turn<H::Session>, peer: &Peer) -> Result<Value> {
        let Turn {
            handle,
            _guard,
            mut cancelled,
            parts,
        } = turn;
        let id = handle.id();
        // Follow the session from here before the prompt is accepted, so the
        // feed carries the whole turn.
        let start = self.host.position(&handle).await.map_err(engine_error)?;
        let mut events = Events::default();
        events.after = start.after;
        let mut feed = self
            .host
            .subscribe(
                Subscribe {
                    session: id,
                    after: events.after,
                },
                true,
            )
            .await
            .map_err(engine_error)?
            .feed;
        if !self
            .host
            .accept_prompt(&handle, parts, cancelled.clone())
            .await
            .map_err(engine_error)?
        {
            return Ok(json!({"stopReason":super::StopReason::Cancelled}));
        }
        // How far the feed itself has come. A replay can take `events` ahead.
        let mut heard = start.after;
        let mut interrupted = false;
        let outcome = self.host.wait_turn(&handle);
        tokio::pin!(outcome);
        let mut questions = BTreeSet::new();
        let mut answers = Dialogs::new();
        let result = loop {
            tokio::select! {
                biased;
                () = stopped(&mut cancelled), if !interrupted => {
                    interrupted = true;
                    // The submit completed before we interrupt the writer. If the turn
                    // already settled in the meantime, the outcome below is authoritative.
                    if let Err(rejection) = handle.submit(command(Command::Interrupt {session:id})).await
                        && rejection.error.kind != ErrorKind::InvalidCommand {
                        return Err(engine_error(rejection.error));
                    }
                }
                result = &mut outcome => break result,
                item = feed.next() => match item.transpose().map_err(engine_error)? {
                    // Native clients negotiate structured forms. ACP uses the configured fallback.
                    Some(FeedItem::Questions(_)) => {}
                    Some(FeedItem::PreviewGap) => events.pause_previews(),
                    Some(FeedItem::Event(event)) => {
                        heard = event.seq().unwrap_or(heard);
                        self.publish(peer, &handle, &mut events, &event, false).await?;
                    }
                    Some(FeedItem::Approvals(snapshot)) => {
                        // The engine settled these without the editor, for
                        // example when the approval timed out.
                        answers.retain(&snapshot.pending);
                        if !snapshot.pending.is_empty() {
                            // The approvals watch can win the poll before the
                            // journal stream delivers its tool-start event.
                            self.replay(peer, &handle, &mut events, false).await?;
                        }
                        for question in snapshot.pending {
                            if questions.insert(question.approval.clone()) {
                                // A permission question can precede operation.started.
                                // Give ACP a pending tool to attach its dialog to.
                                if let Some(update) = events.pending(&question) {
                                    peer.update(id, update).await?;
                                }
                                answers.insert(
                                    question.approval.clone(),
                                    answer(peer, &handle, question),
                                );
                            }
                        }
                    }
                    None => return Err(invalid("session event stream closed during the turn")),
                },
                Some(answer) = answers.next(), if !answers.is_empty() => answer?,
            }
        };
        // Cancel outstanding dialogs before publishing committed terminal updates.
        drop(answers);
        self.replay(peer, &handle, &mut events, false).await?;
        // The turn can end before the feed gets to a live notice, and the
        // replay has none. Follow the feed to the last committed event that a
        // client sees. Nothing marks the end of what comes after that one, so
        // a notice there shows only if the loop above got to it.
        let through = events.after;
        while heard < through
            && let Some(item) = feed.next().await
        {
            match item.map_err(engine_error)? {
                FeedItem::Event(event) => {
                    heard = event.seq().unwrap_or(heard);
                    self.publish(peer, &handle, &mut events, &event, false)
                        .await?;
                }
                FeedItem::PreviewGap => events.pause_previews(),
                // The turn asks nothing any more.
                FeedItem::Approvals(_) | FeedItem::Questions(_) => {}
            }
        }
        let finished = self.host.position(&handle).await.map_err(engine_error)?;
        if finished.revision != start.revision {
            super::send_revision(peer, id, finished.revision).await?;
        }
        Ok(json!({"stopReason":result.map_err(engine_error)?}))
    }
}

/// Waits until the editor cancels the turn.
async fn stopped(cancelled: &mut tokio::sync::watch::Receiver<bool>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a sender that is gone stops the turn as well"
    )]
    let _ = cancelled.wait_for(|cancel| *cancel).await;
}

fn input(block: Input) -> Result<InputPart> {
    match block {
        Input::Text { text } => Ok(InputPart::text(text)),
        Input::Image { mime, data } => Ok(InputPart::Image {
            media_type: MediaType::new(mime).map_err(|error| invalid(error.to_string()))?,
            data,
        }),
        Input::ResourceLink { uri } => {
            if let Ok(url) = url::Url::parse(&uri)
                && url.scheme() == "file"
            {
                // `to_file_path` drops the fragment, so read its line selection first.
                let lines = url.fragment().map(line_fragment).transpose()?.flatten();
                // The decoded path is literal: `%23L12` must not become a line selection.
                let path = url
                    .to_file_path()
                    .map_err(|()| invalid("invalid file resource URI"))?
                    .to_str()
                    .ok_or_else(|| invalid("file path is not UTF-8"))?
                    .to_owned();
                Ok(InputPart::AttachmentPath { path, lines })
            } else {
                Ok(InputPart::Attachment { reference: uri })
            }
        }
        Input::Unsupported => Err(invalid(
            "this agent accepts text, images and resource links",
        )),
    }
}

/// The lines a file link's fragment names, 1-based and inclusive, as editors
/// such as Zed write a selection: `L10`, `L10-20`, `L10-L20` or `L10:20`.
///
/// A fragment that does not start with `L` and a digit names no lines, and
/// the whole file is attached. One that does but is not a valid range, such
/// as `L0`, `L20:10` or `L10C5`, is refused, like `#L` in an `--attach`
/// value, rather than silently attaching more than was selected.
fn line_fragment(fragment: &str) -> Result<Option<LineRange>> {
    let Some(range) = fragment
        .strip_prefix('L')
        .filter(|range| range.starts_with(|c: char| c.is_ascii_digit()))
    else {
        return Ok(None);
    };
    let (start, end) = range
        .split_once(':')
        .or_else(|| {
            let (start, end) = range.split_once('-')?;
            Some((start, end.strip_prefix('L').unwrap_or(end)))
        })
        .unwrap_or((range, range));
    // Digits only: `parse` alone would also take a leading `+`.
    let line = |n: &str| {
        n.parse::<u64>()
            .ok()
            .filter(|_| n.bytes().all(|b| b.is_ascii_digit()))
    };
    match (line(start), line(end)) {
        (Some(start), Some(end)) => LineRange::new(start, end),
        _ => None,
    }
    .map(Some)
    .ok_or_else(|| {
        invalid(format!(
            "file resource link fragment #{fragment} is not a line range such as \
             #L10, #L10-L20 or #L10:20, counted from 1 and not ending before it starts"
        ))
    })
}

async fn answer<S: WireSession>(peer: &Peer, session: &S, question: PendingApproval) -> Result<()> {
    let params = json!({"sessionId":session.id(),"toolCall":{
        "toolCallId":super::events::tool_call(&question.approval),"title":question.summary,"name":question.tool,
        "kind":super::events::tool_kind(&question.tool),
        "content":[{"type":"content","content":super::events::text_block(&question.explanation)}]},
        "options":[{"optionId":"allow","name":"Allow once","kind":"allow_once"},
                   {"optionId":"deny","name":"Deny","kind":"reject_once"}]});
    let response = peer.permission(params).await;
    let allow = response.is_ok_and(|value| {
        value["outcome"]["outcome"] == "selected" && value["outcome"]["optionId"] == "allow"
    });
    let answer = if allow {
        ApprovalAnswer::AllowOnce
    } else {
        ApprovalAnswer::Deny { message: None }
    };
    match session
        .submit(command(Command::AnswerApproval {
            session: session.id(),
            approval: question.approval,
            answer,
        }))
        .await
    {
        Ok(()) => Ok(()),
        Err(err) if err.error.kind == ErrorKind::UnknownApproval => Ok(()),
        Err(err) => Err(engine_error(err.error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attached, McpServers, Position, StopReason, wire::Line};
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex, atomic::AtomicBool},
        time::Duration,
    };
    use tokio::sync::{mpsc, oneshot, watch};
    use verona_model::{
        id::{IdGen, OperationId, Seq, SequentialIdGen, SessionId},
        refs::Timestamp,
    };
    use verona_protocol::{
        command::ClientCommand,
        event::{
            ClientEvent, Durable, DurableEvent, Ephemeral, EphemeralEvent, ErrorInfo, Notice,
            Rejection,
        },
        wire::{Approvals, Subscription, WireEngine},
    };

    type Feed = BoxStream<'static, std::result::Result<FeedItem, ErrorInfo>>;

    #[derive(Clone)]
    struct Session {
        id: SessionId,
        submitted: mpsc::UnboundedSender<Command>,
    }

    #[async_trait]
    impl WireSession for Session {
        fn id(&self) -> SessionId {
            self.id
        }

        async fn submit(&self, command: ClientCommand) -> std::result::Result<(), Rejection> {
            self.submitted
                .send(command.command)
                .expect("test is listening");
            Ok(())
        }
    }

    // One live turn whose approvals and end the test controls.
    struct Host {
        feed: Mutex<Option<Feed>>,
        end: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
        history: Arc<Mutex<Vec<ClientEvent>>>,
    }

    #[async_trait]
    impl WireEngine for Host {
        type Session = Session;

        fn interactive_approvals(&self) -> bool {
            true
        }

        async fn open(&self, command: ClientCommand) -> std::result::Result<Session, Rejection> {
            Err(Rejection {
                command: command.id,
                session: None,
                error: ErrorInfo::new(ErrorKind::InvalidCommand, "sessions are attached directly"),
            })
        }

        async fn subscribe(
            &self,
            _: Subscribe,
            _: bool,
        ) -> std::result::Result<Subscription<Session>, ErrorInfo> {
            let feed = self.feed.lock().unwrap().take().expect("one live feed");
            Ok(Subscription { active: None, feed })
        }
    }

    #[async_trait]
    impl SessionHost for Host {
        async fn position(&self, _: &Session) -> std::result::Result<Position, ErrorInfo> {
            Ok(Position {
                after: Seq::ZERO,
                revision: None,
            })
        }

        async fn history(
            &self,
            _: Subscribe,
        ) -> std::result::Result<Subscription<Session>, ErrorInfo> {
            Ok(Subscription {
                active: None,
                feed: futures::stream::iter(self.history.lock().unwrap().clone())
                    .map(|event| Ok(FeedItem::Event(Box::new(event))))
                    .boxed(),
            })
        }

        async fn accept_prompt(
            &self,
            _: &Session,
            _: Vec<InputPart>,
            _: watch::Receiver<bool>,
        ) -> std::result::Result<bool, ErrorInfo> {
            Ok(true)
        }

        async fn wait_turn(&self, _: &Session) -> std::result::Result<StopReason, ErrorInfo> {
            let end = self.end.lock().await.take().expect("one turn");
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a dropped sender ends the turn too"
            )]
            let _ = end.await;
            Ok(StopReason::EndTurn)
        }
    }

    // Drives `finish_prompt` on the in-crate peer, playing the engine and the editor.
    struct Harness {
        session: SessionId,
        peer: Peer,
        lines: mpsc::UnboundedReceiver<Line>,
        feed: mpsc::UnboundedSender<std::result::Result<FeedItem, ErrorInfo>>,
        history: Arc<Mutex<Vec<ClientEvent>>>,
        submitted: mpsc::UnboundedReceiver<Command>,
        end: Option<oneshot::Sender<()>>,
        turn: tokio::task::JoinHandle<std::result::Result<Value, Value>>,
    }

    impl Harness {
        #[expect(
            clippy::disallowed_methods,
            reason = "Harness keeps the handle, and end() awaits it"
        )]
        fn start() -> Self {
            let session = SequentialIdGen::new().next_id::<SessionId>();
            let (sender, feed) = mpsc::unbounded_channel();
            let history = Arc::default();
            let (end, ended) = oneshot::channel();
            let (submitted, commands) = mpsc::unbounded_channel();
            let handle = Session {
                id: session,
                submitted,
            };
            let project = Arc::new(Project {
                host: Arc::new(Host {
                    feed: Mutex::new(Some(
                        futures::stream::unfold(feed, |mut feed| async move {
                            feed.recv().await.map(|item| (item, feed))
                        })
                        .boxed(),
                    )),
                    end: tokio::sync::Mutex::new(Some(ended)),
                    history: Arc::clone(&history),
                }),
                cwd: PathBuf::from("/").try_into().unwrap(),
                initialized: AtomicBool::new(true),
                loads: tokio::sync::Mutex::new(()),
                sessions: Mutex::new(BTreeMap::from([(
                    session,
                    Arc::new(Attached {
                        handle,
                        servers: McpServers::default(),
                        active_prompt: Arc::default(),
                    }),
                )])),
            });
            let (peer, lines) = Peer::connect(8);
            let prompt = serde_json::from_value(
                json!({"sessionId":session,"prompt":[{"type":"text","text":"Write the file."}]}),
            )
            .unwrap();
            let Ok(reserved) = project.reserve_prompt(prompt) else {
                panic!("reserve the turn");
            };
            let editor = peer.clone();
            let turn = tokio::spawn(async move {
                project
                    .finish_prompt(reserved, &editor)
                    .await
                    .map_err(|error| serde_json::to_value(error).unwrap())
            });
            Self {
                session,
                peer,
                lines,
                feed: sender,
                history,
                submitted: commands,
                end: Some(end),
                turn,
            }
        }

        fn pending(&self, approvals: &[&str]) {
            let pending = approvals
                .iter()
                .map(|approval| PendingApproval {
                    approval: ApprovalId::new(*approval),
                    tool: "write".into(),
                    summary: format!("Write {approval}"),
                    explanation: "Writes ask first.".into(),
                    suggested_rule: None,
                })
                .collect();
            self.feed
                .send(Ok(FeedItem::Approvals(Approvals {
                    session: self.session,
                    pending,
                })))
                .unwrap();
        }

        // The next frame other than a session update.
        async fn next(&mut self) -> Value {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let frame = self.lines.recv().await.expect("adapter output").frame();
                    if frame["method"] != "session/update" {
                        return frame;
                    }
                }
            })
            .await
            .expect("adapter frame")
        }

        async fn submitted(&mut self) -> Command {
            tokio::time::timeout(Duration::from_secs(5), self.submitted.recv())
                .await
                .expect("submitted command")
                .unwrap()
        }

        async fn end(&mut self) -> Value {
            self.end.take().unwrap().send(()).unwrap();
            (&mut self.turn).await.unwrap().unwrap()
        }

        // Frames other than session updates written after the last `next`.
        fn rest(mut self) -> Vec<Value> {
            drop(self.peer);
            let mut frames = vec![];
            while let Ok(line) = self.lines.try_recv() {
                let frame = line.frame();
                if frame["method"] != "session/update" {
                    frames.push(frame);
                }
            }
            frames
        }
    }

    fn cancellation(request: &Value) -> Value {
        json!({"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":request["id"]}})
    }

    fn reply(request: &Value, option: &str) -> Value {
        json!({"jsonrpc":"2.0","id":request["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}})
    }

    fn approval(request: &Value) -> &str {
        request["params"]["toolCall"]["toolCallId"]
            .as_str()
            .unwrap()
    }

    #[tokio::test]
    async fn a_question_settled_without_the_editor_is_cancelled_once_and_the_turn_goes_on() {
        let mut turn = Harness::start();
        turn.pending(&["first", "second"]);
        let mut requests = [turn.next().await, turn.next().await];
        requests.sort_by(|a, b| approval(a).cmp(approval(b)));
        let [first, second] = requests;
        assert_eq!(approval(&first), "first");
        assert_eq!(first["method"], "session/request_permission");
        assert_eq!(approval(&second), "second");

        turn.pending(&["second"]);
        assert_eq!(turn.next().await, cancellation(&first));
        turn.peer.answer(&json!({"jsonrpc":"2.0","id":first["id"],"error":{"code":-32800,"message":"Request cancelled"}}));

        turn.pending(&["second", "third"]);
        let third = turn.next().await;
        assert_eq!(approval(&third), "third");
        turn.peer.answer(&reply(&second, "allow"));
        assert_eq!(
            turn.submitted().await,
            Command::AnswerApproval {
                session: turn.session,
                approval: ApprovalId::new("second"),
                answer: ApprovalAnswer::AllowOnce,
            }
        );
        turn.peer.answer(&reply(&third, "deny"));
        assert_eq!(
            turn.submitted().await,
            Command::AnswerApproval {
                session: turn.session,
                approval: ApprovalId::new("third"),
                answer: ApprovalAnswer::Deny { message: None },
            }
        );
        turn.pending(&[]);
        assert_eq!(turn.end().await["stopReason"], "end_turn");
        assert_eq!(turn.rest(), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn a_live_notice_behind_the_end_of_the_turn_still_reaches_the_editor() {
        let mut turn = Harness::start();
        let ids = SequentialIdGen::new();
        let live = |text: &str| {
            let event = Ephemeral::Notice(Notice::warning(text));
            ClientEvent::from(EphemeralEvent::new(turn.session, event))
        };
        let committed = ClientEvent::from(DurableEvent::new(
            turn.session,
            Seq::new(3),
            ids.next_id(),
            Timestamp::UNIX_EPOCH,
            Durable::Notice(Notice::warning("Recorded.")),
        ));
        let late = [live("Live."), committed.clone(), live("Of the next turn.")];
        turn.history.lock().unwrap().push(committed);
        turn.end.take().unwrap().send(()).unwrap();
        // The recorded notice comes from the journal, so the turn has ended.
        let mut shown = vec![];
        while shown.len() < 2 {
            let update = tokio::time::timeout(Duration::from_secs(5), turn.lines.recv());
            let frame = update.await.expect("an update").expect("output").frame();
            shown.push(frame["params"]["update"]["content"]["text"].clone());
            if shown.len() == 1 {
                for event in late.clone() {
                    turn.feed
                        .send(Ok(FeedItem::Event(Box::new(event))))
                        .unwrap();
                }
            }
        }
        assert_eq!(shown, ["Recorded.\n", "Live.\n"]);
        assert_eq!(
            (&mut turn.turn).await.unwrap().unwrap()["stopReason"],
            "end_turn"
        );
        assert!(turn.lines.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_question_open_when_the_turn_ends_is_cancelled_at_the_end() {
        let mut turn = Harness::start();
        turn.pending(&["open"]);
        let request = turn.next().await;
        assert_eq!(approval(&request), "open");
        assert_eq!(turn.end().await["stopReason"], "end_turn");
        turn.peer.answer(&reply(&request, "allow"));
        assert!(turn.submitted.try_recv().is_err());
        assert_eq!(turn.rest(), vec![cancellation(&request)]);
    }

    #[tokio::test]
    async fn a_question_the_editor_answers_is_not_cancelled() {
        let mut turn = Harness::start();
        turn.pending(&["asked"]);
        let request = turn.next().await;
        turn.peer.answer(&reply(&request, "allow"));
        assert_eq!(
            turn.submitted().await,
            Command::AnswerApproval {
                session: turn.session,
                approval: ApprovalId::new("asked"),
                answer: ApprovalAnswer::AllowOnce,
            }
        );
        turn.pending(&[]);
        assert_eq!(turn.end().await["stopReason"], "end_turn");
        assert_eq!(turn.rest(), Vec::<Value>::new());
    }

    // The engine's two questions about one scope tool call (#1460).
    fn scope_questions() -> [ApprovalId; 2] {
        let operation: OperationId = SequentialIdGen::new().next_id();
        [operation.into(), operation.scope_change_approval()]
    }

    #[tokio::test]
    async fn the_editor_gets_the_second_question_of_a_call_without_a_snapshot_between_the_two() {
        let mut turn = Harness::start();
        let [permission, change] = scope_questions();
        turn.pending(&[permission.as_str()]);
        let first = turn.next().await;
        turn.peer.answer(&reply(&first, "allow"));
        assert_eq!(
            turn.submitted().await,
            Command::AnswerApproval {
                session: turn.session,
                approval: permission.clone(),
                answer: ApprovalAnswer::AllowOnce,
            }
        );

        turn.pending(&[change.as_str()]);
        let second = turn.next().await;
        assert_eq!(second["method"], "session/request_permission");
        assert_eq!(approval(&second), approval(&first));
        turn.peer.answer(&reply(&second, "deny"));
        assert_eq!(
            turn.submitted().await,
            Command::AnswerApproval {
                session: turn.session,
                approval: change,
                answer: ApprovalAnswer::Deny { message: None },
            }
        );
        turn.pending(&[]);
        assert_eq!(turn.end().await["stopReason"], "end_turn");
        assert_eq!(turn.rest(), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn a_late_reply_to_the_first_question_of_a_call_does_not_answer_the_second() {
        let mut turn = Harness::start();
        let [permission, change] = scope_questions();
        turn.pending(&[permission.as_str()]);
        let first = turn.next().await;

        // Another client answered the first question, so its dialog is still
        // open when the second question comes.
        turn.pending(&[change.as_str()]);
        assert_eq!(turn.next().await, cancellation(&first));
        let second = turn.next().await;
        assert_eq!(approval(&second), approval(&first));
        turn.peer.answer(&reply(&first, "allow"));
        turn.peer.answer(&reply(&second, "deny"));
        assert_eq!(
            turn.submitted().await,
            Command::AnswerApproval {
                session: turn.session,
                approval: change,
                answer: ApprovalAnswer::Deny { message: None },
            }
        );
        assert_eq!(turn.end().await["stopReason"], "end_turn");
        assert!(turn.submitted.try_recv().is_err());
        assert_eq!(turn.rest(), Vec::<Value>::new());
    }

    fn image(mime: &str) -> Input {
        serde_json::from_value(json!({"type": "image", "data": "iVBORw0KGgo=", "mimeType": mime}))
            .unwrap()
    }

    #[test]
    fn an_image_keeps_a_valid_media_type_as_the_editor_wrote_it() {
        let Ok(InputPart::Image { media_type, data }) = input(image("image/PNG")) else {
            panic!("expected an image part");
        };
        assert_eq!(media_type.as_str(), "image/PNG");
        assert_eq!(data, "iVBORw0KGgo=");
    }

    #[test]
    fn an_image_whose_media_type_does_not_validate_is_invalid_params() {
        let error = input(image("png")).unwrap_err();
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            json!({"code": -32602, "message": "invalid media type \"png\""})
        );
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "setup failures panic, so they are not mistaken for the error under test"
    )]
    fn parse(uri: &str) -> Result<InputPart> {
        let block = json!({"type":"resource_link","name":"attachment","uri":uri});
        input(serde_json::from_value(block).expect("resource link"))
    }

    fn link(uri: &str) -> InputPart {
        let Ok(part) = parse(uri) else {
            panic!("{uri} is rejected");
        };
        part
    }

    fn file(path: &str, lines: Option<(u64, u64)>) -> InputPart {
        InputPart::AttachmentPath {
            path: path.into(),
            lines: lines.map(|(start, end)| LineRange::new(start, end).expect("a valid range")),
        }
    }

    #[test]
    fn file_resource_links_carry_their_decoded_path_literally() {
        assert_eq!(
            link("file:///w/issue%23L1.md"),
            file("/w/issue#L1.md", None)
        );
        assert_eq!(link("file:///w/notes%23L12"), file("/w/notes#L12", None));
    }

    #[test]
    fn a_line_fragment_selects_lines_of_the_linked_file() {
        for (fragment, lines) in [
            ("L10:20", (10, 20)),
            ("L10-20", (10, 20)),
            ("L10-L20", (10, 20)),
            ("L10", (10, 10)),
            ("L7:7", (7, 7)),
        ] {
            let uri = format!("file:///w/a.rs#{fragment}");
            assert_eq!(link(&uri), file("/w/a.rs", Some(lines)), "{uri}");
        }
        // Zed names a symbol's lines the same way, beside a query the path drops.
        assert_eq!(
            link("file:///w/a.rs?symbol=main#L3:9"),
            file("/w/a.rs", Some((3, 9)))
        );
        // An encoded `#` is part of the name; only the real fragment selects.
        assert_eq!(
            link("file:///w/notes%23L12#L2"),
            file("/w/notes#L12", Some((2, 2)))
        );
    }

    #[test]
    fn other_fragments_attach_the_whole_file() {
        for uri in [
            "file:///w/a.rs#section",
            "file:///w/a.rs#",
            "file:///w/a.rs#L",
            "file:///w/a.rs#Lexicon",
            "file:///w/a.rs#l10",
            "file:///w/a.rs#10:20",
        ] {
            assert_eq!(link(uri), file("/w/a.rs", None), "{uri}");
        }
    }

    #[test]
    fn a_malformed_line_fragment_is_refused() {
        for fragment in [
            "L0",
            "L0-3",
            "L20:10",
            "L20-L10",
            "L10-",
            "L10:",
            "L10-+20",
            "L10C5",
            "L10:20:30",
            "L10-L",
            "L99999999999999999999",
        ] {
            let uri = format!("file:///w/a.rs#{fragment}");
            let Err(error) = parse(&uri) else {
                panic!("{uri} is accepted");
            };
            let error = serde_json::to_value(error).expect("error serializes");
            assert_eq!(error["code"], -32602, "{error}");
            let message = error["message"].as_str().expect("message");
            assert!(message.contains(&format!("#{fragment} ")), "{message}");
        }
    }

    #[test]
    fn other_resource_links_stay_mention_references() {
        assert_eq!(
            link("https://example.com/a#L1"),
            InputPart::Attachment {
                reference: "https://example.com/a#L1".into()
            }
        );
    }
}
