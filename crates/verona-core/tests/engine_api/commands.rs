//! A registered command's definition, capability, grant and contract survive in the journal.
use super::*;
use verona_commands::{
    discover::{LocatedCommand, Origin},
    registry::Registry,
};
use verona_core::scheduler::SchedulerConfig;
use verona_model::{capability::Manual, outcome::ContractResult, refs::ActorRef};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_testkit::scripted::Matcher;

mod decision_evaluation;
mod telemetry;

const REVIEW: &str = "---\ndescription: Review one branch\nrole: reviewer\ncapabilities: [guide]\ntool_grants: [change]\nresult_contract: {type: object, required: [passed], properties: {passed: {type: boolean}}}\n---\nReview {{ args[0] }}.";

fn registry(definitions: &[(&str, &str)]) -> Registry {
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
    let state = handle.reader().state().unwrap();
    assert_eq!(state.scopes.scopes().count(), 0);
    drop((handle, engine));
    let engine = fixture.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(cmd).await.unwrap();
    assert_eq!(handle.reader().state().unwrap(), state);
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
    approve_lifecycle(&handle, &["scope_finish", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("effects")).unwrap(),
        "approved command change\n"
    );
    let state = handle.reader().state().unwrap();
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
    assert_eq!(handle.reader().state().unwrap(), state);
}

fn scoped_engine(
    fixture: &Fixture,
    outer: &ScriptedProvider,
    reviewer: &ScriptedProvider,
) -> verona_core::api::Engine {
    let mut roles =
        verona_core::roles::RoleProviders::new(verona_catalog::model::Catalog::default());
    roles.register("outer", Arc::new(outer.clone()), Credentials::None);
    roles.register("reviewer", Arc::new(reviewer.clone()), Credentials::None);
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            params={}
            [roles.reviewer]
            params={}
            [providers.outer.roles.main]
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
    scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_finish")),
    );
    fixture
        .builder_with_manuals(outer.clone(), true, &[manual])
        .with_commands(registry(&[("review", REVIEW)]))
        .permissions(scheduler)
        .roles(roles)
        .config(config)
        .interactive_approvals()
        .build()
}

pub(super) async fn approve_lifecycle(handle: &SessionHandle, expected: &[&str]) {
    let mut approvals = handle.approvals();
    let mut answered = std::collections::BTreeSet::new();
    for tool in expected {
        let question = tokio::time::timeout(
            Duration::from_secs(5),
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
                    approval: question.id.as_str().into(),
                    answer: ApprovalAnswer::AllowOnce,
                },
            ))
            .await
            .expect("record approval");
    }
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
    let state = handle.reader().state().unwrap();
    assert_eq!(state.attempts.attempts().count(), 2);
    assert!(
        state
            .attempts
            .attempts()
            .all(|attempt| state.context.is_closed(attempt.id))
    );
    assert!(state.grants.active().next().is_none());
}
