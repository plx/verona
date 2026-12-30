//! A registered command's definition, capability, grant and contract survive in the journal.
use super::*;
use verona_catalog::model::Catalog;
use verona_commands::{
    discover::{LocatedCommand, Origin},
    registry::Registry,
};
use verona_core::scheduler::SchedulerConfig;
use verona_model::{
    capability::Manual, control::GrantEndReason, outcome::ContractResult, refs::ActorRef,
};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_testkit::scripted::Matcher;

mod decision_evaluation;
mod telemetry;
mod typed_commands;

const REVIEW: &str = "---\ndescription: Review one branch\nrole: reviewer\ncapabilities: [guide]\ntool_grants: [change]\nresult_contract: {type: object, required: [passed], properties: {passed: {type: boolean}}}\n---\nReview {{ args[0] }}.";

/// A command for the outer model, to invoke while `review` is open.
const CHECK: &str = "---\ndescription: Check one detail\nrole: main\ntool_grants: [change]\nresult_contract: {type: boolean}\n---\nCheck {{ args[0] }}.";

pub(super) fn registry(definitions: &[(&str, &str)]) -> Registry {
    let mut registry = Registry::new();
    for (name, source) in definitions {
        let path = PathBuf::from(format!("{name}.md"));
        registry
            .register_file(LocatedCommand {
                command: verona_commands::command::Command::parse(&path, source)
                    .expect("valid command definition"),
                path,
                origin: Origin::Project,
            })
            .expect("register command definition");
    }
    registry
}

fn invoke(handle: &SessionHandle, id: &str, name: &str, grants: &[&str]) -> ClientCommand {
    ClientCommand::new(
        id,
        Command::InvokeCommand {
            session: handle.id(),
            name: name.into(),
            arguments: vec!["topic".into()],
            input: None,
            grants: grants.iter().map(|s| (*s).into()).collect(),
        },
    )
}

#[tokio::test]
async fn plain_expansion_replays_once_and_invalid_invocations_leave_the_session_untouched() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new().turn(
            Turn::new()
                .expect(Matcher::contains_text("Review topic."))
                .text("Reviewed."),
        ),
    );
    let sources = [
        (
            "plain",
            "---\ndescription: Plain\n---\nReview {{ args[0] }}.",
        ),
        (
            "missing",
            "---\ndescription: Missing capability\ncapabilities: [absent]\nresult_contract: {type: boolean}\n---\nReview.",
        ),
        (
            "unavailable",
            "---\ndescription: Request unknown tool\ntool_grants: [unavailable]\nresult_contract: {type: boolean}\n---\nReview.",
        ),
    ];
    let engine = fixture
        .configured_builder(provider.clone(), true)
        .with_commands(registry(&sources))
        .build();
    let handle = engine.open(start()).await.unwrap();
    let before = handle.reader().head().unwrap();
    for (index, (name, grants, message)) in [
        ("missing", vec![], "unknown command capability"),
        ("plain", vec!["change"], "did not request"),
        ("unavailable", vec!["unavailable"], "is unavailable"),
        ("unknown", vec![], "unknown local command /unknown"),
        ("/unknown", vec![], "unknown local command /unknown"),
        // Only one leading slash is optional, so the second makes the name invalid.
        ("//plain", vec![], r#"invalid command name "//plain""#),
        ("two words", vec![], "invalid command name"),
    ]
    .into_iter()
    .enumerate()
    {
        let err = handle
            .submit(invoke(&handle, &format!("rejected-{index}"), name, &grants))
            .await
            .unwrap_err();
        assert!(err.error.message.contains(message), "{err:?}");
        assert_eq!(handle.reader().head().unwrap(), before);
    }
    let cmd = invoke(&handle, "run", "/plain", &[]);
    handle.submit(cmd.clone()).await.unwrap();
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let state = replayed(&handle).await;
    assert_eq!(state.scopes.scopes().count(), 0);
    drop((handle, engine));
    let engine = fixture.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(cmd).await.unwrap();
    assert_eq!(replayed(&handle).await, state);
}

#[tokio::test]
async fn contracted_command_loads_its_manual_uses_an_expiring_grant_and_validates_its_outcome() {
    let fixture = Fixture::new();
    let outer = ScriptedProvider::new(Script::new().turn(Turn::new().text("Finished.")));
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("Review topic."))
                    .expect(Matcher::contains_text("Follow the durable manual."))
                    .expect(Matcher::contains_text("scope_finish"))
                    .tool_call(
                        "edit",
                        "change",
                        json!({"record":"approved command change"}),
                    ),
            )
            .turn(Turn::new().expect(Matcher::tool_result("edit")).tool_call(
                "bad",
                "scope_finish",
                json!({"structured":{"passed":"yes"}}),
            ))
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("bad"))
                    .expect(Matcher::contains_text("does not meet"))
                    .tool_call(
                        "good",
                        "scope_finish",
                        json!({"structured":{"passed":true},"narrative":"Completed review."}),
                    ),
            ),
    );
    let engine = scoped_engine(&fixture, &outer, &reviewer);
    let handle = engine.open(start()).await.unwrap();
    let cmd = invoke(&handle, "review/1", "review", &["change"]);
    handle.submit(cmd.clone()).await.unwrap();
    // Only the good finish. The bad one is refused without a question (#1453).
    approve_lifecycle(&handle, &["scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("effects")).unwrap(),
        "approved command change\n"
    );
    let state = replayed(&handle).await;
    assert!(state.grants.active().next().is_none());
    let attempt = state.attempts.attempts().next().unwrap();
    let scope = state.scopes.get(attempt.scope_id).unwrap();
    let reference = scope.template_ref().unwrap();
    assert_eq!(
        scope.goal_authority(),
        &ActorRef::Command {
            template_ref: reference
        }
    );
    let saved: Value =
        serde_json::from_slice(&handle.reader().object(reference).unwrap().bytes).unwrap();
    assert_eq!(saved["source"], REVIEW);
    assert_eq!(saved["template"]["id"], "commands/review.md");
    let outcome = state
        .context
        .outcome(
            state
                .context
                .closure(attempt.id)
                .unwrap()
                .outcome_id
                .unwrap(),
        )
        .unwrap();
    let check = outcome.contract_check.as_ref().unwrap();
    assert_eq!(check.result, ContractResult::Met);
    assert_eq!(Some(check.contract_ref), scope.outcome_contract_ref());
    let result: Value = serde_json::from_slice(
        &handle
            .reader()
            .object(outcome.structured_ref.unwrap())
            .unwrap()
            .bytes,
    )
    .unwrap();
    assert_eq!(result, json!({"passed":true}));
    let outer_request = &outer.canonical_requests()[0];
    assert_eq!(outer_request.model.as_str(), "outer-model");
    assert!(
        !serde_json::to_string(&outer_request.items)
            .unwrap()
            .contains("Follow the durable manual.")
    );
    assert!(
        reviewer
            .canonical_requests()
            .iter()
            .all(|r| r.model.as_str() == "review-model")
    );
    drop((engine, handle));
    let engine = fixture.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(cmd).await.unwrap();
    assert_eq!(replayed(&handle).await, state);
}

/// A catalog model that accepts this much input.
pub(super) fn input_limit(tokens: u64) -> Value {
    json!({"tool_call":true,"limit":{"context":240_000,"input":tokens,"output":4096}})
}

fn scoped_engine(
    fixture: &Fixture,
    outer: &ScriptedProvider,
    reviewer: &ScriptedProvider,
) -> verona_core::api::Engine {
    engine_with_catalog(fixture, outer, reviewer, Catalog::default(), None)
}

fn engine_with_catalog(
    fixture: &Fixture,
    outer: &ScriptedProvider,
    reviewer: &ScriptedProvider,
    catalog: Catalog,
    packages: Option<&verona_core::prepare::packages::FrozenPackages>,
) -> verona_core::api::Engine {
    let mut roles = verona_core::roles::RoleProviders::new(catalog);
    roles.register("outer", Arc::new(outer.clone()), Credentials::None);
    roles.register("reviewer", Arc::new(reviewer.clone()), Credentials::None);
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            params={}
            [roles.reviewer]
            params={}
            [roles.compaction]
            params={}
            [providers.outer.roles.main]
            model="outer-model"
            [providers.outer.roles.compaction]
            model="outer-model"
            [providers.reviewer.roles.reviewer]
            model="review-model"
            [providers.priority]
            global=["outer","reviewer"]
        })
        .load()
        .expect("configure scoped model roles");
    let manual = Manual {
        name: "guide".into(),
        description: "A short review guide.".into(),
        body: "Follow the durable manual.".into(),
    };
    let mut scheduler = SchedulerConfig::default();
    for name in ["scope_finish", "scope_retry"] {
        scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    fixture
        .builder_with_resources(
            outer.clone(),
            fixture.fixture_tools(),
            true,
            &[manual],
            None,
            packages,
        )
        .with_commands(registry(&[("review", REVIEW), ("check", CHECK)]))
        .permissions(scheduler)
        .roles(roles)
        .config(config)
        .interactive_approvals()
        .build()
}

pub(super) async fn approve_lifecycle(handle: &SessionHandle, expected: &[&str]) {
    approve_lifecycle_with_timeout(handle, expected, Duration::from_secs(5)).await;
}

/// Some experiments issue several tools and an isolated process before the
/// first approval. The original short deadline remains for direct calls.
pub(super) async fn approve_lifecycle_with_timeout(
    handle: &SessionHandle,
    expected: &[&str],
    timeout: Duration,
) {
    let mut approvals = handle.approvals();
    let mut answered = std::collections::BTreeSet::new();
    for tool in expected {
        let question = tokio::time::timeout(
            timeout,
            approvals.wait_for(|q| q.iter().any(|r| !answered.contains(r.id.as_str()))),
        )
        .await
        .expect("approval request before timeout")
        .expect("writer retained the approval stream")
        .iter()
        .find(|r| !answered.contains(r.id.as_str()))
        .expect("new approval request")
        .clone();
        assert_eq!(&question.tool.as_str(), tool);
        answered.insert(question.id.as_str().to_owned());
        handle
            .submit(ClientCommand::new(
                format!("approve/{}", question.id.as_str()),
                Command::AnswerApproval {
                    session: handle.id(),
                    approval: question.id.clone(),
                    answer: ApprovalAnswer::AllowOnce,
                },
            ))
            .await
            .expect("record approval");
    }
}

fn finish(call: &str, structured: &Value) -> Turn {
    Turn::new().tool_call(call, "scope_finish", json!({ "structured": structured }))
}

#[tokio::test]
async fn a_nested_command_restores_omitted_guidance_and_keeps_complete_placements() {
    use verona_content::item::{Item, Role};
    use verona_core::capabilities::manual_item;
    use verona_model::entry::CapabilityAction;
    use verona_provider::request::RequestSourceRef;

    for truncate in [false, true] {
        let fixture = Fixture::new();
        let manual = |name: &str| Manual {
            name: name.into(),
            description: "Short summary".into(),
            body: format!("Frozen {name} guidance."),
        };
        let manuals = [manual("missing"), manual("visible")];
        let [missing, visible] = manuals
            .each_ref()
            .map(|m| manual_item(m, CapabilityAction::Add));
        let provider = ScriptedProvider::new(
            Script::new()
                .turn(Turn::new().text("Keep this attempt open."))
                .turn(Turn::new().text("Checked.")),
        );
        let sources = [(
            "check",
            "---\ndescription: Check\ncapabilities: [missing, visible]\nresult_contract: {type: boolean}\n---\nCheck this.",
        )];
        let mut adapter = omitting::Omitting::new(provider.clone(), missing.clone());
        adapter.truncate = truncate;
        let engine = fixture
            .builder_with_resources(adapter, fixture.fixture_tools(), true, &manuals, None, None)
            .with_commands(registry(&sources))
            .build();
        let handle = engine.open(start()).await.unwrap();
        for id in ["outer", "inner"] {
            handle
                .submit(invoke(&handle, id, "check", &[]))
                .await
                .unwrap();
            handle.wait_idle().await.unwrap();
        }
        provider.assert_finished();
        let requests = provider.canonical_requests();
        let placements = |index: usize, target: &Item| {
            requests[index]
                .items
                .iter()
                .filter(|i| &i.item == target)
                .map(|i| i.source.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(placements(0, &missing), Vec::<RequestSourceRef>::new());
        assert_eq!(placements(1, &missing).len(), 1);
        assert_eq!(placements(0, &visible).len(), 1);
        assert_eq!(placements(1, &visible), placements(0, &visible));
        let prefix = Item::text(Role::User, "Capability");
        assert_eq!(placements(0, &prefix).len(), usize::from(truncate));
        assert_eq!(placements(1, &prefix), Vec::<RequestSourceRef>::new());
    }
}

#[tokio::test]
async fn a_new_command_id_runs_again_and_a_nested_command_returns_to_its_parent() {
    let fixture = Fixture::new();
    let outer = ScriptedProvider::new(
        Script::new()
            .turn(
                finish("first-check", &json!(true)).expect(Matcher::contains_text("Check topic.")),
            )
            .turn(finish("second-check", &json!(true)))
            .turn(Turn::new().text("Finished.")),
    );
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("The review needs a check."))
            .turn(Turn::new().text("The review needs another check."))
            .turn(Turn::new().tool_call("again", "scope_retry", json!({"lessons":"Check first."})))
            .turn(
                finish("reviewed", &json!({"passed":true}))
                    .expect(Matcher::contains_text("Check first.")),
            ),
    );
    let engine = scoped_engine(&fixture, &outer, &reviewer);
    let handle = engine.open(start()).await.unwrap();

    // The model ends its turn without a finish, so the command stays open.
    handle
        .submit(invoke(&handle, "review/1", "review", &["change"]))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    let state = replayed(&handle).await;
    let [review] = state.context.stack().unwrap().attempt_ids()[..] else {
        panic!("the review is the one open attempt");
    };
    let [grant] = state.grants.active().collect::<Vec<_>>()[..] else {
        panic!("the review has the one grant");
    };
    assert!(grant.ends_with(review));

    // A finish of the nested command ends its own grant and role alone.
    let check = invoke(&handle, "check/1", "check", &["change"]);
    handle.submit(check.clone()).await.unwrap();
    approve_lifecycle(&handle, &["scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    let checked = replayed(&handle).await;
    assert_eq!(checked.context.stack().unwrap().attempt_ids(), [review]);
    assert_eq!(checked.grants.active().collect::<Vec<_>>(), [grant]);
    assert_eq!(outer.canonical_requests().len(), 1);
    assert_eq!(reviewer.canonical_requests().len(), 2);

    // The same command and arguments under a new id run again. The outer
    // command then retries itself, which ends its grant.
    handle
        .submit(invoke(&handle, "check/2", "check", &["change"]))
        .await
        .unwrap();
    approve_lifecycle(&handle, &["scope_finish", "scope_retry", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    outer.assert_finished();
    reviewer.assert_finished();
    let done = replayed(&handle).await;
    assert!(done.context.stack().unwrap().is_empty());
    assert_eq!(done.grants.active().count(), 0);
    assert_eq!(
        done.grants.ended(grant.id).unwrap().ended.reason,
        GrantEndReason::AttemptClosed { attempt_id: review }
    );
    let nested: Vec<_> = done
        .attempts
        .attempts()
        .filter(|attempt| attempt.parent_attempt_id == Some(review))
        .collect();
    let [first, second] = nested[..] else {
        panic!("each id opened one nested attempt, not {nested:?}");
    };
    assert_ne!(first.scope_id, second.scope_id);
    let template = |attempt: &verona_model::scope::ScopeAttempt| {
        let scope = done.scopes.get(attempt.scope_id).unwrap();
        scope.template_ref().unwrap()
    };
    assert_eq!(template(first), template(second));
    let retried = done.attempts.get(review).unwrap();
    let retry = done
        .attempts
        .attempts()
        .find(|attempt| attempt.retry_of == Some(review))
        .unwrap();
    assert_eq!(retry.scope_id, retried.scope_id);

    // The first id again adds nothing, even after the later work.
    let head = handle.reader().head().unwrap();
    handle.submit(check).await.unwrap();
    handle.wait_idle().await.unwrap();
    assert_eq!(handle.reader().head().unwrap(), head);
    assert_eq!(outer.canonical_requests().len(), 3);
    assert_eq!(reviewer.canonical_requests().len(), 4);
    for (provider, model) in [(&outer, "outer-model"), (&reviewer, "review-model")] {
        let requests = provider.canonical_requests();
        assert!(requests.iter().all(|r| r.model.as_str() == model));
    }
}

/// How many times each request shows the manual and the result contract that
/// `review` opens with.
fn opened_with(provider: &ScriptedProvider) -> Vec<[usize; 2]> {
    let requests = provider.canonical_requests();
    let shown = requests.iter().map(|request| {
        let items = serde_json::to_string(&request.items).unwrap();
        ["Follow the durable manual.", "must match this JSON Schema"]
            .map(|text| items.matches(text).count())
    });
    shown.collect()
}

#[tokio::test]
async fn a_retried_command_starts_with_its_manual_and_contract() {
    let fixture = Fixture::new();
    let retry = |call| {
        Turn::new()
            .expect(Matcher::contains_text("Review topic."))
            .tool_call(call, "scope_retry", json!({}))
    };
    let outer = ScriptedProvider::new(Script::new().turn(Turn::new().text("Finished.")));
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(retry("first"))
            // A retry of a retry starts the same way.
            .turn(retry("second"))
            .turn(finish("reviewed", &json!({"passed":true}))),
    );
    let engine = scoped_engine(&fixture, &outer, &reviewer);
    let handle = engine.open(start()).await.unwrap();
    handle
        .submit(invoke(&handle, "review/1", "review", &[]))
        .await
        .unwrap();
    approve_lifecycle(&handle, &["scope_retry", "scope_retry", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    assert_eq!(opened_with(&reviewer), [[1, 1]; 3]);
    assert_eq!(opened_with(&outer), [[0, 0]]);
}

#[tokio::test]
async fn a_command_keeps_its_manual_and_contract_through_a_compaction_and_a_retry() {
    let fixture = Fixture::new();
    let outer = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("Summary of the review so far."))
            .turn(Turn::new().text("Finished.")),
    );
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("finding ".repeat(60_000)))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("Summary of the review so far."))
                    .tool_call("again", "scope_retry", json!({})),
            )
            .turn(finish("reviewed", &json!({"passed":true}))),
    );
    let catalog = verona_catalog::snapshot::from_models_dev_value(
        json!({
            "outer":{"models":{"outer-model":input_limit(200_000)}},
            "reviewer":{"models":{"review-model":input_limit(20_000)}},
        }),
        None,
    )
    .unwrap();
    let engine = engine_with_catalog(&fixture, &outer, &reviewer, catalog, None);
    let handle = engine.open(start()).await.unwrap();
    handle
        .submit(invoke(&handle, "review/1", "review", &[]))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(&handle, &["scope_retry", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    assert_eq!(opened_with(&reviewer), [[1, 1]; 3]);
}

#[tokio::test]
async fn a_standing_finish_grant_cannot_close_a_nested_model_scope() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call("enter", "scope_enter", json!({"goal":"Inspect detail."})))
            .turn(Turn::new().tool_call(
                "leave-detail",
                "scope_finish",
                json!({"narrative":"Detail inspected."}),
            ))
            .turn(Turn::new().tool_call(
                "leave-command",
                "scope_finish",
                json!({"structured":true}),
            ))
            .turn(Turn::new().text("All done.")),
    );
    let mut scheduler = SchedulerConfig::default();
    scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_enter")),
    );
    let sources = [(
        "task",
        "---\ndescription: Task\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nComplete the task.",
    )];
    let engine = fixture
        .configured_builder(provider.clone(), true)
        .with_commands(registry(&sources))
        .permissions(scheduler)
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle
        .submit(invoke(&handle, "task", "task", &["scope_finish"]))
        .await
        .unwrap();
    approve_lifecycle(&handle, &["scope_enter", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let state = replayed(&handle).await;
    assert_eq!(state.attempts.attempts().count(), 2);
    assert!(
        state
            .attempts
            .attempts()
            .all(|attempt| state.context.is_closed(attempt.id))
    );
    assert!(state.grants.active().next().is_none());
}
