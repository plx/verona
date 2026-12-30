//! End-to-end child session and message delivery scenarios (#283).
#[path = "children/alias.rs"]
mod alias;
#[path = "children/inherit.rs"]
mod inherit;
#[path = "children/instructions.rs"]
mod instructions;
#[path = "children/preamble.rs"]
mod preamble;
#[path = "children/reply.rs"]
mod reply;

use super::*;
use verona_core::api::{ChildLimits, ChildResult, ChildSession, Engine};
use verona_model::{id::MessageId, refs::ActorRef};
use verona_testkit::scripted::Matcher;
use verona_types::BilledTokens;

async fn assert_routing(
    parent: &SessionHandle,
    task: MessageId,
    result: MessageId,
    child: &ChildSession,
) {
    let state = replayed(parent).await;
    assert_eq!(state.session.children.len(), 2);
    let child_id = child.handle().id();
    let remote = replayed(child.handle()).await;
    let link = remote.session.parent.expect("child parent link");
    assert!(state.policies.is_some());
    assert_eq!(remote.policies, state.policies);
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
    invocation_count: usize,
) {
    let engine = f.builder(Script::new()).build();
    let parent = engine
        .open(ClientCommand::new(
            "resumed",
            Command::ResumeSession { session: id },
        ))
        .await
        .expect("replay child outcome");
    let first = engine
        .spawn_child(&parent, first_id, "first task")
        .await
        .expect("replay child outcome");
    assert_eq!(first.handle().id(), child_id);
    assert_eq!(first.join().await.expect("replay child outcome"), a);
    assert_eq!(
        replayed(first.handle()).await.invocations.records().count(),
        invocation_count
    );
    assert_eq!(
        replayed(&parent)
            .await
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
            .await
            .expect("replay child outcome")
            .try_collect()
            .await
            .expect("replay child outcome")
    };
    let deliveries = events.iter().filter(|event| {
        let ClientEvent::Durable(row) = event else {
            return false;
        };
        matches!(
            &row.event,
            Durable::PeerMessageReceived { sender, message, in_reply_to, origin, .. }
                if *sender == child_id && *message == a.message
                    && *in_reply_to == Some(first_id) && origin.is_some()
        )
    });
    assert_eq!(deliveries.count(), 1);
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
    let parent = engine.open(start()).await.unwrap();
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
    assert_routing(&parent, first_id, a.message, &first).await;
    assert_routing(&parent, second_id, b.message, &second).await;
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
    check_reopened(&f, id, child_id, first_id, a, 1).await;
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
    let parent = engine.open(start()).await.unwrap();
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
    assert_eq!(replayed(&parent).await.session.children.len(), 1);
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
        let parent = engine.open(start()).await.unwrap();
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
        assert!(!f.root.join("effects").exists());
        assert_eq!(replayed(&parent).await.inbox.messages().count(), 0);
        (parent.id(), child.handle().id())
    };
    let engine = f.builder(Script::new()).build();
    let parent = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: parent_id },
        ))
        .await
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

// The parent link precedes the task. The task alone supplies the ceiling
// for all subsequent settings, even before the first loop snapshot (#673).
async fn assert_plan_history(child: &SessionHandle) {
    let reader = child.reader();
    let state = replayed(child).await;
    let parent = state.session.parent.expect("recorded parent");
    let task = state
        .inbox
        .messages()
        .filter(|m| {
            m.received.from
                == ActorRef::Session {
                    session_id: parent.parent_session_id,
                }
        })
        .map(|m| m.received_seq)
        .min()
        .expect("initial parent task");
    let before = reader
        .offload(move |reader| reader.settings_at(Seq::new(task.get() - 1)))
        .await
        .expect("before the task");
    assert_eq!(
        before.permission_mode(),
        verona_types::PermissionMode::Default
    );
    assert!(before.ambient().is_empty());
    for at in [task, reader.head().expect("child head")] {
        let settings = reader
            .offload(move |reader| reader.settings_at(at))
            .await
            .expect("parent-limited settings");
        assert_eq!(
            settings.permission_mode(),
            verona_types::PermissionMode::Plan
        );
        assert_eq!(
            settings.ambient()["permissions"]["default_mode"].as_str(),
            Some("plan")
        );
    }
}

#[tokio::test]
async fn child_keeps_its_parents_plan_ceiling_after_checkout_trust_changes() {
    let f = Fixture::new();
    let cfg = |trusted, mode| {
        let mut cfg = verona_config::load::Loader::new()
            .flag(format!("permissions.default_mode={mode}"))
            .load()
            .unwrap();
        cfg.set_workspace_trusted(trusted);
        cfg
    };
    for initial_mode in ["bypass", "plan"] {
        let child_id = {
            let engine = f
                .builder(Script::new().turn(Turn::new().text("ready")))
                .config(cfg(false, initial_mode))
                .build();
            let parent = engine
                .open(ClientCommand::new(
                    initial_mode,
                    Command::StartSession {
                        cwd: None,
                        controls: vec![Control::PermissionMode {
                            mode: PermissionMode::Plan,
                        }],
                    },
                ))
                .await
                .unwrap();
            let child = engine
                .spawn_child(&parent, SystemIdGen.next_id(), "plan only")
                .await
                .unwrap();
            child.handle().wait_idle().await.unwrap();
            assert_plan_history(child.handle()).await;
            child.handle().id()
        };
        for trusted in [true, false] {
            let script = Script::new()
                .turn(Turn::new().tool_call(
                    format!("write-{trusted}"),
                    "change",
                    json!({"record":"forbidden"}),
                ))
                .turn(
                    Turn::new()
                        .expect(Matcher::contains_text("denied"))
                        .text("planned"),
                );
            let engine = f.builder(script).config(cfg(trusted, "bypass")).build();
            let child = engine
                .open(ClientCommand::new(
                    format!("open-{trusted}"),
                    Command::ResumeSession { session: child_id },
                ))
                .await
                .unwrap();
            child
                .submit(ClientCommand::new(
                    format!("act-{trusted}"),
                    Command::SendMessage {
                        session: child_id,
                        content: vec![InputPart::text("continue plan")],
                    },
                ))
                .await
                .unwrap();
            child.wait_idle().await.unwrap();
            assert_plan_history(&child).await;
            assert!(!f.root.join("effects").exists());
        }
    }
}

fn counts(input: u64, output: u64) -> verona_provider::event::Usage {
    verona_provider::event::Usage {
        input_tokens: Some(BilledTokens::new(input)),
        output_tokens: Some(BilledTokens::new(output)),
        ..Default::default()
    }
}
fn configured_budget(f: &Fixture, p: ScriptedProvider, flags: &[&str], price: u64) -> Engine {
    let catalog = verona_catalog::snapshot::from_models_dev_value(
        json!({"scripted":{"models":{
            "metered":{"limit":{"context":10000,"output":1000},"cost":{"input":price,"output":0}}
        }}}),
        None,
    )
    .expect("valid test pricing");
    let config = verona_config::load::Loader::new()
        .flags(flags.iter().copied())
        .load()
        .expect("valid host budget");
    f.builder_with_provider(p)
        .config(config)
        .roles(verona_core::roles::RoleProviders::new(catalog))
        .build()
}

#[tokio::test]
async fn concurrent_children_cannot_both_spend_the_last_family_allowance() {
    use verona_core::budgets::Metric;
    use verona_core::r#loop::LoopStop;
    for (name, cap, metric) in [
        ("tokens", 10, Metric::Tokens),
        ("cost_microusd", 8, Metric::CostMicrousd),
        ("iterations", 1, Metric::Iterations),
    ] {
        let f = Fixture::new();
        let turn = Turn::new()
            .delay(Duration::from_millis(100))
            .model("metered")
            .usage(counts(8, 2))
            .text("one reply");
        let p = ScriptedProvider::new(Script::new().turn(turn));
        let engine = configured_budget(
            &f,
            p.clone(),
            &[&format!("budgets.session.{name}={cap}")],
            1,
        );
        let parent = engine.open(start()).await.unwrap();
        let (left, right) = tokio::join!(
            engine.spawn_child(&parent, SystemIdGen.next_id(), "left"),
            engine.spawn_child(&parent, SystemIdGen.next_id(), "right")
        );
        let (left, right) = (left.unwrap(), right.unwrap());
        let (a, b) = tokio::join!(left.join(), right.join());
        assert_eq!(a.unwrap().status, verona_core::api::ChildStatus::Stopped);
        assert_eq!(b.unwrap().status, verona_core::api::ChildStatus::Stopped);
        assert_eq!(p.canonical_requests().len(), 1, "{name}");
        let a = replayed(left.handle()).await;
        let b = replayed(right.handle()).await;
        assert_eq!(
            a.invocations.records().count() + b.invocations.records().count(),
            1
        );
        let ancestor = format!("ancestor/{}/session/{name}", parent.id());
        assert_eq!(a.controls.budgets[&ancestor].spent, cap);
        assert_eq!(b.controls.budgets[&ancestor].spent, cap);
        assert_eq!(
            left.join().await.unwrap().status,
            verona_core::api::ChildStatus::Stopped
        );
        parent.submit(message(&parent)).await.unwrap();
        let end = parent.wait_idle().await.unwrap().unwrap();
        let LoopStop::BudgetLimit(reason) = end.stop else {
            panic!("expected shared budget stop");
        };
        assert_eq!(reason.metric, metric);
        assert_eq!(reason.ancestor, None);
        assert_eq!(reason.spent, Some(cap));
        assert_eq!(p.canonical_requests().len(), 1);
    }
}

#[tokio::test]
async fn inherited_child_limits_clip_each_child_and_replay_aggregate_cost_at_frozen_prices() {
    let f = Fixture::new();
    let task = SystemIdGen.next_id();
    let flags = [
        "budgets.child.tokens=3",
        "budgets.session.cost_microusd=100",
    ];
    let p = ScriptedProvider::new(
        Script::new().turn(
            Turn::new()
                .model("metered")
                .usage(counts(3, 0))
                .text("old price"),
        ),
    );
    let (parent_id, first_result) = {
        let engine = configured_budget(&f, p, &flags, 1);
        let parent = engine.open(start()).await.unwrap();
        let child = engine.spawn_child(&parent, task, "first").await.unwrap();
        let result = child.join().await.unwrap();
        assert_eq!(result.status, verona_core::api::ChildStatus::Stopped);
        assert_eq!(result.text, "old price");
        assert!(result.reason.as_ref().unwrap().contains("session/tokens"));
        assert_eq!(
            replayed(child.handle()).await.controls.budgets["session/tokens"].limit,
            Some(3)
        );
        (parent.id(), result)
    };
    let p = ScriptedProvider::new(
        Script::new().turn(
            Turn::new()
                .model("metered")
                .usage(counts(3, 0))
                .text("new price"),
        ),
    );
    let engine = configured_budget(&f, p.clone(), &flags, 40);
    let parent = engine
        .open(ClientCommand::new(
            "again",
            Command::ResumeSession { session: parent_id },
        ))
        .await
        .unwrap();
    let first = engine.spawn_child(&parent, task, "first").await.unwrap();
    assert_eq!(first.join().await.unwrap(), first_result);
    let second = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "second")
        .await
        .unwrap();
    second.join().await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    let result = parent.wait_idle().await.unwrap().unwrap();
    let verona_core::r#loop::LoopStop::BudgetLimit(reason) = result.stop else {
        panic!("expected combined cost");
    };
    assert_eq!(reason.spent, Some(123));
    assert_eq!(
        replayed(&parent).await.controls.budgets["session/cost_microusd"].spent,
        123
    );
    assert_eq!(p.canonical_requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn child_elapsed_allowance_cancels_a_model_wait_before_its_parent_deadline() {
    let f = Fixture::new();
    let p = ScriptedProvider::new(
        Script::new().turn(Turn::new().delay(Duration::from_secs(180)).text("late")),
    );
    let engine = configured_budget(
        &f,
        p,
        &[
            "budgets.child.elapsed_ms=60000",
            "budgets.session.elapsed_ms=120000",
        ],
        1,
    );
    let parent = engine.open(start()).await.unwrap();
    let child = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "slow task")
        .await
        .unwrap();
    let result = child.join().await.unwrap();
    assert_eq!(result.status, verona_core::api::ChildStatus::Stopped);
    assert!(
        result
            .reason
            .as_ref()
            .unwrap()
            .contains("elapsed_ms reached its limit of 60000")
    );
    assert_eq!(
        replayed(child.handle()).await.controls.budgets["session/elapsed_ms"].spent,
        60000
    );
}

#[tokio::test]
async fn separate_engines_reopen_children_and_spend_the_last_ancestor_iteration_once() {
    let f = Fixture::new();
    let flags = ["budgets.session.iterations=3"];
    let (parent_id, a, b) = {
        let p = ScriptedProvider::new(
            Script::new()
                .turn(Turn::new().text("first"))
                .turn(Turn::new().text("second")),
        );
        let engine = configured_budget(&f, p, &flags, 1);
        let root = engine.open(start()).await.unwrap();
        let a = engine
            .spawn_child(&root, SystemIdGen.next_id(), "first task")
            .await
            .unwrap();
        a.join().await.unwrap();
        let b = engine
            .spawn_child(&root, SystemIdGen.next_id(), "second task")
            .await
            .unwrap();
        b.join().await.unwrap();
        (root.id(), a.handle().id(), b.handle().id())
    };
    let p = ScriptedProvider::new(
        Script::new().turn(Turn::new().delay(Duration::from_millis(100)).text("last")),
    );
    let first_engine = configured_budget(&f, p.clone(), &flags, 1);
    let second_engine = configured_budget(&f, p.clone(), &flags, 1);
    let resume = async |engine: &Engine, session: SessionId| {
        engine
            .open(ClientCommand::new(
                "reopen",
                Command::ResumeSession { session },
            ))
            .await
            .unwrap()
    };
    let a = resume(&first_engine, a).await;
    let b = resume(&second_engine, b).await;
    let (first, second) = tokio::join!(a.submit(message(&a)), b.submit(message(&b)));
    first.unwrap();
    second.unwrap();
    let (first, second) = tokio::join!(a.wait_idle(), b.wait_idle());
    for result in [first, second] {
        let verona_core::r#loop::LoopStop::BudgetLimit(limit) = result.unwrap().unwrap().stop
        else {
            panic!("expected aggregate iteration stop")
        };
        assert_eq!(limit.ancestor, Some(parent_id));
        assert_eq!(limit.spent, Some(3));
    }
    assert_eq!(p.canonical_requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn siblings_with_independent_allowances_can_dispatch_concurrently() {
    let f = Fixture::new();
    let p = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().delay(Duration::from_secs(120)).text("slow"))
            .turn(Turn::new().text("fast")),
    );
    let engine = configured_budget(&f, p.clone(), &["budgets.child.iterations=3"], 1);
    let root = engine.open(start()).await.unwrap();
    let first = engine
        .spawn_child(&root, SystemIdGen.next_id(), "slow")
        .await
        .unwrap();
    while p.canonical_requests().is_empty() {
        tokio::task::yield_now().await;
    }
    let second = engine
        .spawn_child(&root, SystemIdGen.next_id(), "fast")
        .await
        .unwrap();
    assert_eq!(second.join().await.unwrap().text, "fast");
    assert_eq!(replayed(first.handle()).await.outbox.messages().count(), 0);
    assert_eq!(first.join().await.unwrap().text, "slow");
}

#[tokio::test]
async fn grandchildren_are_billed_once_at_every_ancestor() {
    let f = Fixture::new();
    let p = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().usage(counts(2, 1)).text("first"))
            .turn(Turn::new().usage(counts(3, 1)).text("second")),
    );
    let engine = configured_budget(&f, p.clone(), &["budgets.session.tokens=7"], 1);
    let root = engine.open(start()).await.unwrap();
    let child = engine
        .spawn_child(&root, SystemIdGen.next_id(), "first")
        .await
        .unwrap();
    child.join().await.unwrap();
    let gc = engine
        .spawn_child(child.handle(), SystemIdGen.next_id(), "second")
        .await
        .unwrap();
    gc.join().await.unwrap();
    let state = replayed(gc.handle()).await;
    let count = |id| state.controls.budgets[&format!("ancestor/{id}/session/tokens")].spent;
    assert_eq!(state.controls.budgets["session/tokens"].spent, 4);
    assert_eq!(count(child.handle().id()), 7);
    assert_eq!(count(root.id()), 7);
    root.submit(message(&root)).await.unwrap();
    let verona_core::r#loop::LoopStop::BudgetLimit(stop) =
        root.wait_idle().await.unwrap().unwrap().stop
    else {
        panic!("expected root to include its grandchild")
    };
    assert_eq!(stop.spent, Some(7));
    assert_eq!(p.canonical_requests().len(), 2);
}

async fn pin_child_model(parent: &SessionHandle, role: &str, model: &str) {
    parent
        .submit(ClientCommand::new(
            format!("pin/{role}/{model}"),
            Command::SetControl {
                session: parent.id(),
                control: Control::ModelOverride {
                    role: role.into(),
                    provider: "scripted".into(),
                    model: model.into(),
                    effort: None,
                },
            },
        ))
        .await
        .expect("set child model override");
}

async fn child_resolutions(handle: &SessionHandle) -> Vec<(String, String)> {
    let reader = handle.reader();
    let state = replayed(handle).await;
    state
        .invocations
        .records()
        .map(|record| {
            let get = |reference| {
                reader
                    .object(reference)
                    .expect("read an immutable invocation object")
                    .bytes
            };
            let frozen: verona_core::prepare::FrozenModelConfig =
                serde_json::from_slice(&get(record.input.model_config_ref))
                    .expect("decode frozen model config");
            let selection: verona_core::roles::RecordedResolution =
                serde_json::from_slice(&get(frozen
                    .role_resolution_ref
                    .expect("role resolution is recorded")))
                .expect("decode role resolution");
            let trace: verona_roles::resolve::Trace =
                serde_json::from_slice(&get(selection.trace_ref)).expect("decode selection trace");
            assert_ne!(trace.steps(), []);
            assert_eq!(selection.model.as_str(), frozen.config.model.as_str());
            (selection.role.to_string(), selection.model.to_string())
        })
        .collect()
}

#[tokio::test]
async fn children_freeze_their_role_and_parent_pins_across_retries_and_restart() {
    let f = Fixture::new();
    let task = SystemIdGen.next_id();
    let (parent_id, child_id) = {
        let p = ScriptedProvider::new(Script::new().turn(Turn::new().text("done")));
        let engine = f.builder_with_provider(p.clone()).build();
        let parent = engine.open(start()).await.unwrap();
        pin_child_model(&parent, "child", "original").await;
        let child = engine
            .spawn_child(&parent, task, "investigate")
            .await
            .unwrap();
        child.join().await.unwrap();
        assert_eq!(p.canonical_requests()[0].model.as_str(), "original");
        assert_eq!(
            child_resolutions(child.handle()).await,
            [("child".into(), "original".into())]
        );
        pin_child_model(&parent, "child", "later").await;
        (parent.id(), child.handle().id())
    };
    let p = ScriptedProvider::new(Script::new().turn(Turn::new().text("again")));
    let engine = f.builder_with_provider(p.clone()).build();
    let parent = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: parent_id },
        ))
        .await
        .unwrap();
    let child = engine
        .spawn_child(&parent, task, "investigate")
        .await
        .unwrap();
    assert_eq!(child.handle().id(), child_id);
    assert!(
        engine
            .spawn_child_with_role(
                &parent,
                task,
                "investigate",
                verona_core::api::ChildRole {
                    role: "reviewer".into(),
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    child
        .handle()
        .submit(message(child.handle()))
        .await
        .unwrap();
    child.handle().wait_idle().await.unwrap();
    assert_eq!(
        child_resolutions(child.handle()).await,
        vec![("child".into(), "original".into()); 2]
    );
    assert_eq!(p.canonical_requests().len(), 1);
    assert_eq!(p.canonical_requests()[0].model.as_str(), "original");
}

#[tokio::test]
async fn agent_role_can_replace_one_inherited_pin_or_opt_out_of_inheritance() {
    use verona_core::{api::ChildRole, controls::ModelOverride};
    let f = Fixture::new();
    let p = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("inherited"))
            .turn(Turn::new().text("pinned"))
            .turn(Turn::new().text("own preferences")),
    );
    let engine = f.builder_with_provider(p.clone()).build();
    let parent = engine.open(start()).await.unwrap();
    pin_child_model(&parent, "reviewer", "parent-review-model").await;
    for (model, inherit, expected) in [
        (None, true, "parent-review-model"),
        (Some("agent-model"), true, "agent-model"),
        (None, false, "scripted"),
    ] {
        let role = ChildRole {
            role: "reviewer".into(),
            model: model.map(|model| ModelOverride {
                provider: "scripted".into(),
                model: model.into(),
                effort: None,
            }),
            inherit_overrides: inherit,
        };
        let child = engine
            .spawn_child_with_role(&parent, SystemIdGen.next_id(), "review", role)
            .await
            .unwrap();
        child.join().await.unwrap();
        let reader = child.handle().reader();
        let settings = reader
            .offload(|reader| reader.settings_at(reader.head()?))
            .await
            .unwrap();
        assert_eq!(settings.role().as_str(), "reviewer");
        assert_eq!(
            settings
                .overrides()
                .get("reviewer")
                .map(|pin| pin.model.as_str()),
            inherit.then_some(expected)
        );
        assert_eq!(
            child_resolutions(child.handle()).await,
            [("reviewer".into(), expected.into())]
        );
        assert_eq!(
            p.canonical_requests().last().unwrap().model.as_str(),
            expected
        );
    }
}
