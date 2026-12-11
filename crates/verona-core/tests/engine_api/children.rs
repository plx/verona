//! End-to-end child session and message delivery scenarios (#283).
use super::*;
use verona_core::api::{ChildLimits, ChildResult, ChildSession, Engine};
use verona_model::{id::MessageId, refs::ActorRef};
use verona_testkit::scripted::Matcher;

fn assert_routing(
    parent: &SessionHandle,
    task: MessageId,
    result: MessageId,
    child: &ChildSession,
) {
    let state = parent.reader().state().expect("replay session state");
    assert_eq!(state.session.children.len(), 2);
    let child_id = child.handle().id();
    let remote = child
        .handle()
        .reader()
        .state()
        .expect("replay session state");
    let link = remote.session.parent.expect("child parent link");
    assert_eq!(link.cause, state.session.children[&child_id].1);
    assert_eq!(link.parent_session_id, parent.id());
    let initial = remote.inbox.get(task).expect("initial task");
    assert_eq!(
        initial.received.origin,
        Some(state.outbox.get(task).expect("initial task").sent_by)
    );
    let returned = state.inbox.get(result).expect("child reply");
    assert_eq!(
        returned.received.origin,
        Some(remote.outbox.get(result).expect("child reply").sent_by)
    );
    assert_eq!(
        returned.received.from,
        ActorRef::Session {
            session_id: child_id
        }
    );
    assert_eq!(returned.received.in_reply_to, Some(task));
    assert_eq!(returned.presented_in, []);
}

async fn check_limits_and_redelivery(
    engine: &Engine,
    parent: &SessionHandle,
    first: &ChildSession,
    first_id: MessageId,
) {
    assert!(
        engine
            .spawn_child(first.handle(), SystemIdGen.next_id(), "too deep")
            .await
            .expect_err("spawn exceeds configured limit")
            .message
            .contains("depth")
    );
    assert!(
        engine
            .spawn_child(parent, SystemIdGen.next_id(), "too wide")
            .await
            .expect_err("spawn exceeds configured limit")
            .message
            .contains("fan-out")
    );
    assert!(
        engine
            .spawn_child(parent, first_id, "different task")
            .await
            .is_err()
    );
    let update = SystemIdGen.next_id();
    assert_eq!(
        first
            .send(first.handle().id(), update, "extra detail")
            .await
            .expect("send stable peer message"),
        update
    );
    assert_eq!(
        first
            .send(first.handle().id(), update, "extra detail")
            .await
            .expect("send stable peer message"),
        update
    );
    assert!(
        first
            .send(first.handle().id(), update, "different detail")
            .await
            .is_err()
    );
}

async fn check_reopened(
    f: &Fixture,
    id: SessionId,
    child_id: SessionId,
    first_id: MessageId,
    a: ChildResult,
) {
    let engine = f.builder(Script::new()).build();
    let parent = engine
        .open(ClientCommand::new(
            "resumed",
            Command::ResumeSession { session: id },
        ))
        .expect("replay child outcome");
    let first = engine
        .spawn_child(&parent, first_id, "first task")
        .await
        .expect("replay child outcome");
    assert_eq!(first.handle().id(), child_id);
    assert_eq!(first.join().await.expect("replay child outcome"), a);
    assert_eq!(
        first
            .handle()
            .reader()
            .state()
            .expect("replay child outcome")
            .invocations
            .records()
            .count(),
        1
    );
    assert_eq!(
        parent
            .reader()
            .state()
            .expect("replay child outcome")
            .inbox
            .get(a.message)
            .expect("replay child outcome")
            .presented_in
            .len(),
        1
    );
    let events: Vec<_> = {
        let reader = parent.reader();
        drop((parent, first, engine));
        reader
            .subscribe(Seq::ZERO)
            .expect("replay child outcome")
            .try_collect()
            .await
            .expect("replay child outcome")
    };
    assert!(events.iter().any(|e| matches!(e, ClientEvent::Durable(e)
        if matches!(&e.event, Durable::PeerMessageReceived {sender, message, in_reply_to, origin, ..}
            if *sender==child_id && *message==a.message && *in_reply_to==Some(first_id) && origin.is_some()))));
}

#[tokio::test]
async fn two_child_sessions_deliver_isolated_results_once_across_restart() {
    let f = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("private parent transcript"))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("first task"))
                    .text("found the first answer"),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("second task"))
                    .text("found the second answer"),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("found the first answer"))
                    .expect(Matcher::contains_text("found the second answer"))
                    .text("combined"),
            ),
    );
    let engine = f
        .builder_with_provider(provider.clone())
        .child_limits(ChildLimits {
            max_depth: 1,
            max_children: 2,
        })
        .build();
    let parent = engine.open(start()).unwrap();
    parent.submit(message(&parent)).await.unwrap();
    parent.wait_idle().await.unwrap();
    let first_id: MessageId = SystemIdGen.next_id();
    let second_id: MessageId = SystemIdGen.next_id();
    let first = engine
        .spawn_child(&parent, first_id, "first task")
        .await
        .unwrap();
    first.handle().wait_idle().await.unwrap();
    let second = engine
        .spawn_child(&parent, second_id, "second task")
        .await
        .unwrap();
    let (a, b) = tokio::join!(first.join(), second.join());
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.status, verona_core::api::ChildStatus::Completed);
    assert_eq!(a.text, "found the first answer");
    assert_eq!(b.text, "found the second answer");
    assert_ne!(first.handle().id(), second.handle().id());
    assert_routing(&parent, first_id, a.message, &first);
    assert_routing(&parent, second_id, b.message, &second);
    for request in &provider.canonical_requests()[1..3] {
        assert!(
            !serde_json::to_string(&request.items)
                .unwrap()
                .contains("private parent transcript")
        );
    }
    check_limits_and_redelivery(&engine, &parent, &first, first_id).await;
    parent
        .submit(ClientCommand::new(
            "combine",
            Command::SendMessage {
                session: parent.id(),
                content: vec![InputPart::text("combine")],
            },
        ))
        .await
        .unwrap();
    parent.wait_idle().await.unwrap();
    assert_eq!(provider.canonical_requests().len(), 4);
    let id = parent.id();
    let child_id = first.handle().id();
    drop((first, second, parent, engine));
    check_reopened(&f, id, child_id, first_id, a).await;
}

#[tokio::test]
async fn concurrent_child_reservations_share_the_writer_and_obey_its_fan_out_cap() {
    let f = Fixture::new();
    let engine = f
        .builder(
            Script::new()
                .turn(Turn::new().delay(Duration::from_millis(150)).text("parent"))
                .turn(Turn::new().text("child"))
                .turn(Turn::new().text("after receipt")),
        )
        .child_limits(ChildLimits {
            max_depth: 1,
            max_children: 1,
        })
        .build();
    let parent = engine.open(start()).unwrap();
    parent.submit(message(&parent)).await.unwrap();
    let a = SystemIdGen.next_id();
    let b = SystemIdGen.next_id();
    let (left, right) = tokio::join!(
        engine.spawn_child(&parent, a, "left"),
        engine.spawn_child(&parent, b, "right")
    );
    let (child, err) = match (left, right) {
        (Ok(child), Err(error)) | (Err(error), Ok(child)) => (child, error),
        other => panic!("unexpected reservations {other:?}"),
    };
    assert!(err.message.contains("fan-out"));
    let (first, second) = tokio::join!(child.join(), child.join());
    assert_eq!(first.unwrap(), second.unwrap());
    parent.wait_idle().await.unwrap();
    assert_eq!(parent.reader().state().unwrap().session.children.len(), 1);
}

#[tokio::test]
async fn unjoined_child_reports_original_outcome_after_restart_and_inherits_plan_mode() {
    let f = Fixture::new();
    let task = SystemIdGen.next_id();
    let (parent_id, child_id) = {
        let engine = f
            .builder(
                Script::new()
                    .turn(Turn::new().tool_call(
                        "change",
                        "change",
                        json!({"record":"child write"}),
                    ))
                    .turn(Turn::new().text("planned change")),
            )
            .config(
                verona_config::load::Loader::new()
                    .flag("permissions.default_mode=bypass")
                    .load()
                    .unwrap(),
            )
            .build();
        let parent = engine.open(start()).unwrap();
        parent
            .submit(ClientCommand::new(
                "restrict",
                Command::SetControl {
                    session: parent.id(),
                    control: Control::PermissionMode {
                        mode: PermissionMode::Plan,
                    },
                },
            ))
            .await
            .unwrap();
        let child = engine
            .spawn_child(&parent, task, "plan a change")
            .await
            .unwrap();
        child.handle().wait_idle().await.unwrap();
        assert!(!f.0.join("effects").exists());
        assert_eq!(parent.reader().state().unwrap().inbox.messages().count(), 0);
        (parent.id(), child.handle().id())
    };
    let engine = f.builder(Script::new()).build();
    let parent = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: parent_id },
        ))
        .unwrap();
    let child = engine
        .spawn_child(&parent, task, "plan a change")
        .await
        .unwrap();
    assert_eq!(child.handle().id(), child_id);
    let result = child.join().await.unwrap();
    assert_eq!(result.status, verona_core::api::ChildStatus::Completed);
    assert_eq!(result.text, "planned change");
}
