//! Prompt turns, streaming notifications, cancellation and permission answers (#287).
use super::wire::Result;
use super::{Peer, Project, SessionHost, command, engine_error, events::Events, invalid};
use futures::{StreamExt, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::PoisonError;
use verona_protocol::{
    command::{ApprovalAnswer, Command, InputPart, LineRange},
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

struct PromptLease(std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>);
impl Drop for PromptLease {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

pub(super) struct Turn<S> {
    handle: S,
    _guard: PromptLease,
    cancelled: tokio::sync::watch::Receiver<bool>,
    parts: Vec<InputPart>,
    events: Events,
    start: super::Position,
    feed: futures::stream::BoxStream<
        'static,
        std::result::Result<FeedItem, verona_protocol::event::ErrorInfo>,
    >,
}

impl<H: SessionHost> Project<H> {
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
        let guard = PromptLease(session.active_prompt.clone());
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
        Ok(Turn {
            handle: handle.clone(),
            _guard: guard,
            cancelled,
            parts,
            events,
            start,
            feed,
        })
    }

    pub(super) async fn finish_prompt(&self, turn: Turn<H::Session>, peer: &Peer) -> Result<Value> {
        let Turn {
            handle,
            _guard,
            mut cancelled,
            parts,
            mut events,
            start,
            mut feed,
        } = turn;
        let id = handle.id();
        if !self
            .host
            .accept_prompt(&handle, parts, cancelled.clone())
            .await
            .map_err(engine_error)?
        {
            return Ok(json!({"stopReason":super::StopReason::Cancelled}));
        }
        let mut interrupted = false;
        let outcome = self.host.wait_turn(&handle);
        tokio::pin!(outcome);
        let mut questions = BTreeSet::new();
        let mut answers = FuturesUnordered::new();
        let result = loop {
            tokio::select! {
                biased;
                () = async { let _ = cancelled.wait_for(|cancel| *cancel).await; }, if !interrupted => {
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
                    Some(FeedItem::Event(event)) => self.publish(peer, &handle, &mut events, &event, false).await?,
                    Some(FeedItem::Approvals(snapshot)) => {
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
                                answers.push(answer(peer, &handle, question));
                            }
                        }
                    }
                    None => return Err(invalid("session event stream closed during the turn")),
                },
                Some(answer) = answers.next(), if !answers.is_empty() => answer?,
            }
        };
        // Withdraw outstanding dialogs before publishing committed terminal updates.
        drop(answers);
        self.replay(peer, &handle, &mut events, false).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
