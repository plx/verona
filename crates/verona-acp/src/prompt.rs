//! Prompt turns, streaming notifications, cancellation and permission answers (#287).
use super::wire::Result;
use super::{Peer, Project, SessionHost, command, engine_error, events::Events, invalid};
use futures::{StreamExt, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use verona_protocol::{
    command::{ApprovalAnswer, Command, InputPart},
    event::ErrorKind,
    wire::{FeedItem, PendingApproval, Subscribe, WireSession},
};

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

pub(super) struct Turn<S> {
    handle: S,
    _guard: tokio::sync::OwnedMutexGuard<()>,
    events: Events,
    start: super::Position,
    feed: futures::stream::BoxStream<
        'static,
        std::result::Result<FeedItem, verona_protocol::event::ErrorInfo>,
    >,
}

impl<H: SessionHost> Project<H> {
    pub(super) async fn start_prompt(&self, request: Prompt) -> Result<Turn<H::Session>> {
        let session = self.get(&request.session_id)?;
        let handle = &session.handle;
        let guard = session
            .prompt
            .clone()
            .try_lock_owned()
            .map_err(|_| invalid("a prompt is already active"))?;
        let id = handle.id();
        let parts = request
            .prompt
            .into_iter()
            .map(input)
            .collect::<Result<Vec<_>>>()?;
        let mut events = Events::default();
        let start = self.host.position(handle).map_err(engine_error)?;
        events.after = start.after;
        let feed = self
            .host
            .subscribe(
                Subscribe {
                    session: id,
                    after: events.after,
                },
                true,
            )
            .map_err(engine_error)?
            .feed;
        handle
            .submit(command(Command::SendMessage {
                session: id,
                content: parts,
            }))
            .await
            .map_err(|r| engine_error(r.error))?;
        Ok(Turn {
            handle: handle.clone(),
            _guard: guard,
            events,
            start,
            feed,
        })
    }

    pub(super) async fn finish_prompt(&self, turn: Turn<H::Session>, peer: &Peer) -> Result<Value> {
        let Turn {
            handle,
            _guard,
            mut events,
            start,
            mut feed,
        } = turn;
        let id = handle.id();
        let outcome = self.host.wait_turn(&handle);
        tokio::pin!(outcome);
        let mut questions = BTreeSet::new();
        let mut answers = FuturesUnordered::new();
        let result = loop {
            tokio::select! {
                result = &mut outcome => break result,
                item = feed.next() => match item.transpose().map_err(engine_error)? {
                    Some(FeedItem::Event(event)) => self.publish(peer, id, &mut events, &event, false).await?,
                    Some(FeedItem::Approvals(snapshot)) => {
                        if !snapshot.pending.is_empty() {
                            // The approvals watch can win the poll before the
                            // journal stream delivers its tool-start event.
                            self.replay(peer, id, &mut events, false).await?;
                        }
                        for question in snapshot.pending {
                            if questions.insert(question.approval.clone()) {
                                // A permission question can precede operation.started.
                                // Give ACP a pending tool to attach its dialog to.
                                if let Some(update) = events.pending(&question) {
                                    peer.update(id, update).await?;
                                }
                                answers.push(answer(peer, &handle, question));
                            }
                        }
                    }
                    None => return Err(invalid("session event stream closed during the turn")),
                },
                Some(answer) = answers.next(), if !answers.is_empty() => answer?,
            }
        };
        self.replay(peer, id, &mut events, false).await?;
        let finished = self.host.position(&handle).map_err(engine_error)?;
        if finished.revision != start.revision {
            super::send_revision(peer, id, finished.revision).await?;
        }
        Ok(json!({"stopReason":result.map_err(engine_error)?}))
    }
}

fn input(block: Input) -> Result<InputPart> {
    match block {
        Input::Text { text } => Ok(InputPart::text(text)),
        Input::Image { mime, data } => Ok(InputPart::Image {
            media_type: mime,
            data,
        }),
        Input::ResourceLink { uri } => {
            let reference = if let Ok(url) = url::Url::parse(&uri)
                && url.scheme() == "file"
            {
                url.to_file_path()
                    .map_err(|()| invalid("invalid file resource URI"))?
                    .to_str()
                    .ok_or_else(|| invalid("file path is not UTF-8"))?
                    .to_owned()
            } else {
                uri
            };
            Ok(InputPart::Attachment { reference })
        }
        Input::Unsupported => Err(invalid(
            "this agent accepts text, images and resource links",
        )),
    }
}

async fn answer<S: WireSession>(peer: &Peer, session: &S, question: PendingApproval) -> Result<()> {
    let params = json!({"sessionId":session.id(),"toolCall":{
        "toolCallId":question.approval,"title":question.summary,"name":question.tool,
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
