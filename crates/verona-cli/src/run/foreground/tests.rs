//! Scripted foreground writer and credential-free cold replay (#1634, #1643, #1645).

use std::{sync::Arc, time::Duration};

use super::*;
use crate::run::tests::{project_paths, scripted_engine};
use futures::FutureExt;
use verona_config::paths::ProjectDataPaths;
use verona_model::id::ProjectId;
use verona_protocol::{
    event::{OutputPart, StopReason},
    wire::{FeedItem, Subscribe},
};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
use verona_tools::registry::{ToolOrigin, ToolRegistry};

pub(crate) struct Recording {
    _root: tempfile::TempDir,
    project: ProjectDataPaths,
    provider: Arc<ScriptedProvider>,
}

struct Fixture {
    recording: Recording,
    driver: Foreground,
}

impl Recording {
    pub(crate) fn project_id(&self) -> ProjectId {
        self.project.id().clone()
    }

    pub(crate) fn requests(&self) -> usize {
        self.provider.requests().len()
    }

    pub(crate) fn store(&self) -> verona_store::layout::ProjectStore {
        verona_store::layout::ProjectStore::open(
            self.project.dir(),
            Arc::new(verona_store::catalog::ModelIndexer),
        )
        .unwrap()
    }

    pub(crate) async fn reopen(&self, session: SessionId) -> Vec<DurableEvent> {
        replay(&self.project, session).await
    }

    pub(crate) async fn open(script: Script) -> (Self, Foreground) {
        let (root, project, provider, engine) = crate::runtime::blocking(move || {
            let root = tempfile::tempdir()?;
            let project = project_paths(root.path());
            let provider = Arc::new(ScriptedProvider::new(script));
            let mut tools = ToolRegistry::new();
            tools.register(
                ToolOrigin::Builtin,
                Arc::new(verona_tools_session::ask_user::AskUserTool),
            )?;
            let engine = scripted_engine(&project, &provider, 4, tools)
                .interactive_approvals()
                .build();
            Ok((root, project, provider, engine))
        })
        .await
        .unwrap();
        let opening = Opening::New {
            controls: vec![],
            project: project.clone(),
        };
        let driver = Foreground::open(engine, opening).await.unwrap();
        (
            Self {
                _root: root,
                project,
                provider,
            },
            driver,
        )
    }

    pub(crate) async fn finish(
        self,
        driver: Foreground,
        expected_requests: usize,
    ) -> Vec<DurableEvent> {
        let session = driver.reader().id();
        driver.close().await.unwrap();
        let rows = self.reopen(session).await;
        assert_eq!(self.requests(), expected_requests);
        self.provider.assert_finished();
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.event, Durable::InvocationStarted { .. }))
                .count(),
            expected_requests
        );
        rows
    }
}

impl Foreground {
    pub(crate) async fn stop_for_test(&self) {
        self.engine.suspend().await.unwrap();
    }
}

impl Fixture {
    async fn open(script: Script) -> Self {
        let (recording, driver) = Recording::open(script).await;
        Self { recording, driver }
    }

    async fn send(&mut self, id: &str) -> (Settlement, Vec<Update>) {
        let mut updates = Vec::new();
        let settlement = tokio::time::timeout(
            Duration::from_secs(30),
            self.driver
                .turn(id.into(), "scripted question".into(), |update| {
                    updates.push(update);
                }),
        )
        .await
        .expect("turn settled")
        .unwrap();
        (settlement, updates)
    }

    async fn finish(self, expected_requests: usize) -> Vec<DurableEvent> {
        self.recording.finish(self.driver, expected_requests).await
    }
}

async fn replay(project: &ProjectDataPaths, session: SessionId) -> Vec<DurableEvent> {
    let mut replay = Engine::replay(
        project.dir(),
        Subscribe {
            session,
            after: Seq::ZERO,
        },
    )
    .await
    .unwrap();
    assert!(replay.active.is_none());
    let mut rows = Vec::new();
    while let Some(frame) = replay.feed.next().await {
        let FeedItem::Event(event) = frame.unwrap() else {
            panic!("offline replay exposed live state");
        };
        let ClientEvent::Durable(row) = *event else {
            panic!("offline replay included a preview or rejection");
        };
        rows.push(row);
    }
    rows
}

fn committed(updates: &[Update]) -> Vec<DurableEvent> {
    updates
        .iter()
        .filter_map(|update| {
            if let Update::Committed(row) = update {
                Some((**row).clone())
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn receipt_precedes_stream_and_committed_answer_survives_close() {
    let turn = Turn::new()
        .expect(Matcher::contains_text("scripted question"))
        .text("West gate.")
        .delay(Duration::from_secs(2));
    let mut fixture = Fixture::open(Script::new().turn(turn)).await;
    let (settled, updates) = fixture.send("message/1").await;
    assert!(matches!(&updates[0], Update::Accepted(id) if id.as_str() == "message/1"));
    assert!(matches!(&updates[1], Update::Approvals(list) if list.is_empty()));
    assert!(matches!(&updates[2], Update::Questions(list) if list.is_empty()));
    let previews = updates
        .iter()
        .filter_map(|update| {
            if let Update::Preview(preview) = update
                && let Ephemeral::TextDelta { text, .. } = &preview.event
            {
                return Some(text.as_str());
            }
            None
        })
        .collect::<String>();
    assert_eq!(previews, "West gate.");
    assert_eq!(settled.outcome, Outcome::Stopped(LoopStop::EndTurn));
    let rows = committed(&updates);
    let last = rows.last().unwrap();
    assert!(matches!(&last.event, Durable::InvocationFinished {
        outcome: InvocationOutcome::Completed { stop: StopReason::EndTurn },
        output, ..
    } if matches!(output.as_slice(), [OutputPart::Text { text }] if text == "West gate.")));
    assert_eq!(settled.cursor.last(), last.seq);
    // The append of the assistant's output has no client event.
    assert!(settled.head > last.seq);
    assert_eq!(settled.cursor.session(), fixture.driver.reader().id());
    assert_eq!(
        settled.head,
        fixture
            .driver
            .reader()
            .offload(SessionReader::head)
            .await
            .unwrap()
    );
    assert_eq!(fixture.finish(1).await, rows);
}

#[tokio::test]
async fn a_repeated_id_neither_resends_nor_borrows_the_last_outcome() {
    let script = Script::new()
        .turn(Turn::new().text("First."))
        .turn(Turn::new().text("Second."));
    let mut fixture = Fixture::open(script).await;
    let (first, updates) = fixture.send("first").await;
    let mut rows = committed(&updates);
    let (second, updates) = fixture.send("second").await;
    assert!(second.cursor.last() > first.cursor.last());
    rows.extend(committed(&updates));
    let (duplicate, updates) = fixture.send("first").await;
    assert!(matches!(&updates[0], Update::Accepted(id) if id.as_str() == "first"));
    assert_eq!(duplicate.outcome, Outcome::Repeated);
    assert_eq!(duplicate.cursor, second.cursor);
    assert_eq!(duplicate.head, second.head);
    assert_eq!(committed(&updates), Vec::<DurableEvent>::new());
    assert_eq!(fixture.finish(2).await, rows);
}

#[tokio::test]
async fn failures_before_and_during_streaming_keep_the_kind_and_do_not_resend() {
    for during in [false, true] {
        let mut detail = ErrorDetail::new("private provider reply\x1b".repeat(1000));
        detail.request_id = Some("private request id".into());
        let error = ProviderError::InvalidRequest(detail);
        let turn = if during {
            Turn::new().text("partial").fail(error)
        } else {
            Turn::error(error)
        };
        let mut fixture = Fixture::open(Script::new().turn(turn)).await;
        let (settled, updates) = fixture.send("failure").await;
        assert_eq!(settled.outcome, Outcome::Failed(ErrorKind::InvalidRequest));
        let rows = committed(&updates);
        let last = rows.last().unwrap();
        let Durable::InvocationFinished {
            outcome: InvocationOutcome::Failed { error },
            output,
            ..
        } = &last.event
        else {
            panic!("missing durable failure");
        };
        assert_eq!(
            error,
            &ErrorInfo::new(ErrorKind::InvalidRequest, "request failed")
        );
        if during {
            assert!(matches!(output.as_slice(), [OutputPart::Text { text }] if text == "partial"));
        } else {
            assert_eq!(output.as_slice(), []);
        }
        assert_eq!(settled.cursor.last(), last.seq);
        let cold = fixture.finish(1).await;
        let recorded = cold.last().unwrap();
        assert_eq!(recorded.id, last.id);
        assert!(matches!(&recorded.event, Durable::InvocationFinished {
            outcome: InvocationOutcome::Failed { error }, ..
        } if error.kind == ErrorKind::InvalidRequest));
    }
}

#[tokio::test]
async fn rejection_has_no_receipt_or_recorded_message() {
    let mut fixture = Fixture::open(Script::new()).await;
    fixture.driver.stop_for_test().await;
    let (settled, updates) = fixture.send("rejected").await;
    assert_eq!(
        settled.outcome,
        Outcome::Rejected(ErrorKind::InvalidCommand)
    );
    assert!(
        !updates
            .iter()
            .any(|event| matches!(event, Update::Accepted(_)))
    );
    let rows = fixture.finish(0).await;
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row.event, Durable::MessageReceived { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn losing_the_feed_stops_accepted_work_before_the_host_closes() {
    let turn = Turn::new().text("part").delay(Duration::from_secs(60));
    let mut fixture = Fixture::open(Script::new().turn(turn)).await;
    let driver = &mut fixture.driver;
    let session = driver.cursor().session();
    // Fail an actual subscription only once streaming has started. The
    // provider would otherwise be free to continue after the host's error.
    let feed = driver
        .reader()
        .subscribe(driver.cursor().last())
        .await
        .unwrap()
        .map(move |event| match event {
            Ok(ClientEvent::Ephemeral(_)) => Err(ApiError::Missing(session)),
            other => other,
        })
        .boxed();
    let mut updates = Vec::new();
    let error = driver
        .submit_on_feed("active".into(), "start".into(), feed, |event| {
            updates.push(event);
        })
        .await
        .unwrap_err();
    assert!(matches!(updates.first(), Some(Update::Accepted(_))));
    assert!(
        matches!(error.downcast_ref::<ApiError>(), Some(ApiError::Missing(id)) if *id == session)
    );
    let stopped = driver
        .handle
        .wait_idle_for_client()
        .now_or_never()
        .expect("the writer must already be idle")
        .unwrap()
        .unwrap();
    assert_eq!(stopped.stop, LoopStop::Interrupted);
    let rows = fixture.finish(1).await;
    assert!(rows.iter().any(|row| matches!(
        row.event,
        Durable::InvocationFinished {
            outcome: InvocationOutcome::Interrupted,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn abandoning_the_feed_cannot_queue_another_prompt_and_close_settles_the_writer() {
    let turn = Turn::new().text("part").delay(Duration::from_secs(60));
    let mut fixture = Fixture::open(Script::new().turn(turn)).await;
    let streaming = tokio::sync::Notify::new();
    let abandoned = fixture
        .driver
        .turn("active".into(), "start".into(), |update| {
            if matches!(update, Update::Preview(_)) {
                streaming.notify_one();
            }
        });
    tokio::select! {
        () = streaming.notified() => {}
        result = abandoned => panic!("turn ended before the live preview: {result:?}"),
    }
    let next = fixture
        .driver
        .turn("next".into(), "again".into(), |_| {})
        .await;
    assert!(next.is_err());
    let rows = fixture.finish(1).await;
    assert!(rows.iter().any(|row| matches!(
        row.event,
        Durable::InvocationFinished {
            outcome: InvocationOutcome::Interrupted,
            ..
        }
    )));
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row.event, Durable::SessionEnded { .. }))
    );
}
