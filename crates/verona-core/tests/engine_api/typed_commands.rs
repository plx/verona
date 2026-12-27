//! A checked package preview enters the ordinary command lifecycle (#1596).

use super::*;
use std::fs;
use verona_commands::command::typed::{
    CommandCaller::{Model, User},
    CommandPlacement::{Prompt, Scope},
};
use verona_config::packages::Candidates;
use verona_core::prepare::{
    commands::{BoundCommand, CommandPreview},
    packages::{FrozenPackages, PackagePlan},
};
use verona_exec::env::Roots;
use verona_tools::validate::SchemaCache;
use verona_types::resource::ResourceName;

const SOURCE: &str = r#"---
description: Review one source file.
parameters: ":inputs"
caller: user
placement: scope
goal: "Review retries in {{ params.path }}"
role: reviewer
manuals: [":guide"]
tool_grants: [change, scope_finish, unavailable]
result_contract: ":findings"
---
Inspect {{ params.path }} at {{ params.depth }} depth."#;
const MANUAL: &str = "Follow the durable manual. Keep {{ broken literal.";
const PROMPT: &str = "Inspect {{ literal }} at quick depth.";
const GOAL: &str = "Review retries in {{ literal }}";

fn capture(fixture: &Fixture, source: &str) -> FrozenPackages {
    let root = fixture.root.canonicalize().unwrap();
    let package = root.join("packages/review");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("package.yaml"),
        r"
version: 1
resources:
  command: {kind: command, source: COMMAND.md, public: true}
  plain: {kind: command, source: plain.md, public: true}
  inputs: {kind: schema, source: inputs.json}
  findings: {kind: schema, source: findings.json}
  invalid: {kind: schema, source: invalid.json}
  guide: {kind: manual, source: MANUAL.md}
",
    )
    .unwrap();
    fs::write(package.join("COMMAND.md"), source).unwrap();
    fs::write(package.join("plain.md"), "---\ndescription: Plain\nparameters: ':inputs'\ncaller: user\nplacement: prompt\n---\nInspect {{ params.path }} at {{ params.depth }} depth.").unwrap();
    fs::write(
        package.join("inputs.json"),
        r#"{
        "type":"object","additionalProperties":false,
        "properties":{"path":{"type":"string"},"depth":{"type":"string"}},
        "required":["path","depth"]
    }"#,
    )
    .unwrap();
    fs::write(
        package.join("findings.json"),
        r#"{
        "type":"object","additionalProperties":false,
        "properties":{"passed":{"type":"boolean"}},"required":["passed"]
    }"#,
    )
    .unwrap();
    fs::write(
        package.join("invalid.json"),
        r#"{"type":"object","additionalProperties":true}"#,
    )
    .unwrap();
    fs::write(package.join("MANUAL.md"), MANUAL).unwrap();
    let plan = PackagePlan {
        workspace: Some(("packages".parse().unwrap(), Candidates::Immediate)),
        ..PackagePlan::default()
    };
    plan.prepare(
        &SchedulerConfig::default(),
        &verona_testkit::checkout::config_root(&root),
        &Roots::new(&root).unwrap(),
    )
    .unwrap()
    .freeze([])
    .unwrap()
}

fn parameters() -> Value {
    json!({"path":"{{ literal }}","depth":"quick"})
}

fn preview(frozen: &FrozenPackages, name: &str) -> CommandPreview {
    let label = format!("@workspace//review:{name}").parse().unwrap();
    let bound = BoundCommand::bind(frozen, &SchemaCache::new(), label).unwrap();
    bound
        .preview(User, bound.definition().placement(), parameters())
        .unwrap()
}

fn grants(names: &[&str]) -> Vec<ResourceName> {
    names.iter().map(|name| name.parse().unwrap()).collect()
}

fn object(handle: &SessionHandle, reference: verona_model::id::ObjectRef) -> Value {
    serde_json::from_slice(&handle.reader().object(reference).unwrap().bytes).unwrap()
}

#[tokio::test]
async fn denied_work_changes_nothing_and_a_plain_expansion_records_its_input_once() {
    let fixture = Fixture::new();
    let frozen = capture(&fixture, SOURCE);
    let plain = preview(&frozen, "plain");
    let command = preview(&frozen, "command");
    let outer = ScriptedProvider::new(
        Script::new().turn(
            Turn::new()
                .expect(Matcher::contains_text(PROMPT))
                .text("Reviewed."),
        ),
    );
    let reviewer = ScriptedProvider::new(Script::new());
    let engine = engine_with_catalog(
        &fixture,
        &outer,
        &reviewer,
        Catalog::default(),
        Some(&frozen),
    );
    let handle = engine.open(start()).await.unwrap();
    let before = handle.reader().head().unwrap();
    for invalid in [
        SOURCE.replace(":guide", ":missing"),
        SOURCE.replace(":findings", ":invalid"),
    ] {
        let broken = capture(&fixture, &invalid);
        let label = "@workspace//review:command".parse().unwrap();
        assert!(BoundCommand::bind(&broken, &SchemaCache::new(), label).is_err());
    }
    let changed = capture(&fixture, &SOURCE.replace("source file", "file"));
    let different_revision = preview(&changed, "command");
    assert_eq!(different_revision.prompt(), command.prompt());
    assert_ne!(
        different_revision.command().revision(),
        command.command().revision()
    );
    for (caller, placement, selected, approved, expected) in [
        (Model, Scope, &command, vec![], "user"),
        (User, Prompt, &command, vec![], "placement"),
        (User, Scope, &command, grants(&["read"]), "did not request"),
        (
            User,
            Scope,
            &command,
            grants(&["unavailable"]),
            "unavailable",
        ),
        (
            User,
            Scope,
            &different_revision,
            grants(&["change"]),
            "epoch",
        ),
        (User, Prompt, &plain, grants(&["change"]), "did not request"),
    ] {
        let error = handle
            .invoke_typed_command(caller, placement, selected.clone(), approved)
            .await
            .unwrap_err();
        assert!(error.message.contains(expected), "{error:?}");
        assert_eq!(handle.reader().head().unwrap(), before);
    }
    handle
        .invoke_typed_command(User, Prompt, plain, vec![])
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    outer.assert_finished();
    reviewer.assert_finished();
    let state = replayed(&handle).await;
    assert_eq!(state.attempts.attempts().count(), 0);
    assert_eq!(state.grants.active().count(), 0);
    let message = &state.inbox.messages().next().unwrap().received;
    assert_eq!(message.from, ActorRef::User);
    let item = object(&handle, message.content_ref);
    let source = serde_json::from_value(item["input_sources"][0].clone()).unwrap();
    let definition = object(&handle, source);
    assert_eq!(definition["typed"]["parameters"], parameters());
    assert_eq!(definition["typed"]["prompt"], PROMPT);
    assert_eq!(definition["typed"]["placement"], "prompt");
}

#[tokio::test]
async fn the_recorded_preview_and_literal_load_survive_correction_fold_and_replay() {
    let fixture = Fixture::new();
    let frozen = capture(&fixture, SOURCE);
    let command = preview(&frozen, "command");
    assert_eq!(command.prompt(), PROMPT);
    assert_eq!(command.goal(), GOAL);
    let outer = ScriptedProvider::new(Script::new().turn(Turn::new().text("Done.")));
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text(PROMPT))
                    .expect(Matcher::contains_text(GOAL))
                    .expect(Matcher::contains_text(MANUAL))
                    .tool_call("edit", "change", json!({"record":"approved once"})),
            )
            .turn(Turn::new().expect(Matcher::tool_result("edit")).tool_call(
                "bad",
                "scope_finish",
                json!({"structured":{"passed":"incorrect"}}),
            ))
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("bad"))
                    .expect(Matcher::contains_text("#/passed"))
                    .tool_call(
                        "good",
                        "scope_finish",
                        json!({"structured":{"passed":true}}),
                    ),
            ),
    );
    let engine = engine_with_catalog(
        &fixture,
        &outer,
        &reviewer,
        Catalog::default(),
        Some(&frozen),
    );
    let handle = engine.open(start()).await.unwrap();
    handle
        .invoke_typed_command(User, Scope, command.clone(), grants(&["change"]))
        .await
        .unwrap();
    // Only the corrected finish reaches normal lifecycle review.
    approve_lifecycle(&handle, &["scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    assert_eq!(
        fs::read_to_string(fixture.root.join("effects")).unwrap(),
        "approved once\n"
    );
    assert_eq!(opened_with(&reviewer), [[1, 1]; 3]);
    assert_eq!(opened_with(&outer), [[0, 0]]);
    let state = replayed(&handle).await;
    assert_eq!(state.grants.active().count(), 0);
    assert!(state.context.stack().unwrap().is_empty());
    let attempt = state.attempts.attempts().next().unwrap();
    let scope = state.scopes.get(attempt.scope_id).unwrap();
    let template_ref = scope.template_ref().unwrap();
    assert_eq!(scope.goal_authority(), &ActorRef::Command { template_ref });
    let saved = object(&handle, template_ref);
    assert_eq!(saved["source"], SOURCE);
    assert_eq!(saved["template"], json!(command.command().template()));
    assert_eq!(
        saved["typed"]["revision"],
        json!(command.command().revision())
    );
    assert_eq!(saved["typed"]["caller"], "user");
    assert_eq!(saved["typed"]["parameters"], parameters());
    assert_eq!(saved["typed"]["prompt"], PROMPT);
    assert_eq!(saved["typed"]["goal"], GOAL);
    assert_eq!(object(&handle, scope.goal_ref()), GOAL);
    let closure = state.context.closure(attempt.id).unwrap();
    let outcome = state.context.outcome(closure.outcome_id.unwrap()).unwrap();
    assert_eq!(
        outcome.contract_check.as_ref().unwrap().result,
        ContractResult::Met
    );
    assert_eq!(
        object(&handle, outcome.structured_ref.unwrap()),
        json!({"passed":true})
    );
    drop((engine, handle));
    fs::write(
        fixture.root.join("packages/review/COMMAND.md"),
        SOURCE.replace("caller: user", "caller: model"),
    )
    .unwrap();
    let reopened = fixture.builder(Script::new()).build();
    let handle = reopened.open(start()).await.unwrap();
    assert_eq!(replayed(&handle).await, state);
    assert_eq!(
        fs::read_to_string(fixture.root.join("effects")).unwrap(),
        "approved once\n"
    );
}

#[tokio::test]
async fn compaction_and_retry_restore_requirements_but_only_the_first_attempt_has_authority() {
    let fixture = Fixture::new();
    let frozen = capture(&fixture, SOURCE);
    let command = preview(&frozen, "command");
    let outer = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("Summary so far."))
            .turn(Turn::new().text("Done.")),
    );
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("finding ".repeat(60_000)))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("Summary so far."))
                    .expect(Matcher::contains_text(GOAL))
                    .tool_call("again", "scope_retry", json!({})),
            )
            .turn(Turn::new().expect(Matcher::contains_text(GOAL)).tool_call(
                "done",
                "scope_finish",
                json!({"structured":{"passed":true}}),
            )),
    );
    let catalog = verona_catalog::snapshot::from_models_dev_value(
        json!({
            "outer":{"models":{"outer-model":input_limit(200_000)}},
            "reviewer":{"models":{"review-model":input_limit(20_000)}}
        }),
        None,
    )
    .unwrap();
    let engine = engine_with_catalog(&fixture, &outer, &reviewer, catalog, Some(&frozen));
    let handle = engine.open(start()).await.unwrap();
    handle
        .invoke_typed_command(User, Scope, command, grants(&["scope_finish"]))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    let first = replayed(&handle).await;
    let [attempt] = first.context.stack().unwrap().attempt_ids()[..] else {
        panic!("expected a single open attempt")
    };
    let [grant] = first.grants.active().collect::<Vec<_>>()[..] else {
        panic!("expected one attempt grant")
    };
    assert!(grant.ends_with(attempt));
    handle.submit(message(&handle)).await.unwrap();
    // A leaked standing grant would bypass the second question.
    approve_lifecycle(&handle, &["scope_retry", "scope_finish"]).await;
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    let done = replayed(&handle).await;
    assert_eq!(done.grants.active().count(), 0);
    assert_eq!(
        done.grants.ended(grant.id).unwrap().ended.reason,
        GrantEndReason::AttemptClosed {
            attempt_id: attempt
        }
    );
    assert_eq!(opened_with(&reviewer), [[1, 1]; 3]);
}

fn nested_previews(frozen: &FrozenPackages) -> [CommandPreview; 2] {
    let parent = preview(frozen, "command");
    let nested = parent
        .command()
        .preview(User, Scope, json!({"path":"second.rs","depth":"quick"}))
        .unwrap();
    [parent, nested]
}

async fn enter_both(
    handle: &SessionHandle,
    commands: [CommandPreview; 2],
) -> [verona_provider::request::RequestSourceRef; 2] {
    use verona_model::entry::{CapabilityAction, EntryBody};

    for command in commands {
        handle
            .invoke_typed_command(User, Scope, command, grants(&["scope_finish"]))
            .await
            .unwrap();
        handle.wait_idle().await.unwrap();
    }

    // Both openings must retain the same immutable requirement for retries
    // and compaction, even when the parent already delivered its text.
    let state = replayed(handle).await;
    assert_eq!(state.context.stack().unwrap().attempt_ids().len(), 2);
    let requirements: Vec<_> = state
        .context
        .head()
        .unwrap()
        .entries()
        .into_iter()
        .filter_map(|entry| match entry.body {
            EntryBody::Capability {
                action: CapabilityAction::Add,
                capability_ref,
            } => Some((entry.id(), capability_ref)),
            _ => None,
        })
        .collect();
    let [(first, parent_manual), (second, nested_manual)] = requirements.as_slice() else {
        panic!("expected one recorded requirement per opening");
    };
    assert_ne!(first, second);
    assert_eq!(parent_manual, nested_manual);
    [*first, *second].map(verona_core::prepare::entry_source)
}

#[tokio::test]
async fn nested_commands_record_both_requirements_but_show_inherited_guidance_once() {
    let fixture = Fixture::new();
    let frozen = capture(&fixture, SOURCE);
    let outer = ScriptedProvider::new(Script::new().turn(Turn::new().text("Done.")));
    let reviewer = ScriptedProvider::new(
        Script::new()
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text(MANUAL))
                    .text("Check a second file."),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("Inspect second.rs at quick depth."))
                    .expect(Matcher::contains_text(MANUAL))
                    .text("Ready to finish."),
            )
            .turn(finish("inner", &json!({"passed":true})))
            .turn(finish("parent", &json!({"passed":true}))),
    );
    let engine = engine_with_catalog(
        &fixture,
        &outer,
        &reviewer,
        Catalog::default(),
        Some(&frozen),
    );
    let handle = engine.open(start()).await.unwrap();
    let [parent, nested] = enter_both(&handle, nested_previews(&frozen)).await;
    let sent = reviewer.canonical_requests();
    assert!(sent[1].items.iter().any(|item| item.source == parent));
    assert!(!sent[1].items.iter().any(|item| item.source == nested));
    assert_eq!(opened_with(&reviewer), [[1, 1], [1, 2]]);

    // Returning from the child must leave the parent's copy available.
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    reviewer.assert_finished();
    outer.assert_finished();
    assert_eq!(opened_with(&reviewer), [[1, 1], [1, 2], [1, 2], [1, 1]]);
    assert_eq!(opened_with(&outer), [[0, 0]]);
    let done = replayed(&handle).await;
    assert!(done.context.stack().unwrap().is_empty());
    assert_eq!(done.grants.active().count(), 0);
}

#[tokio::test]
async fn a_nested_command_delivers_the_manual_omitted_by_its_parent() {
    use verona_model::entry::CapabilityAction;

    let fixture = Fixture::new();
    let frozen = capture(&fixture, &SOURCE.replace("role: reviewer\n", ""));
    let commands = nested_previews(&frozen);
    let bound = commands[0].command();
    let request = &bound.manuals()[0];
    let guide = frozen
        .manual_dependency(bound.definition().label(), &request.label)
        .unwrap();
    let selected = guide.select(request.section.as_ref()).unwrap();
    let manual =
        verona_core::capabilities::manual_item(selected[0].manual(), CapabilityAction::Add);

    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("Check a second file."))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text(MANUAL))
                    .text("Ready to finish."),
            ),
    );
    let engine = fixture
        .builder_with_resources(
            omitting::Omitting::new(provider.clone(), manual),
            fixture.fixture_tools(),
            true,
            &[],
            None,
            Some(&frozen),
        )
        .build();
    let handle = engine.open(start()).await.unwrap();
    let [_, nested] = enter_both(&handle, commands).await;
    provider.assert_finished();
    assert_eq!(opened_with(&provider), [[0, 1], [1, 2]]);
    let sent = provider.canonical_requests();
    assert!(sent[1].items.iter().any(|item| item.source == nested));
}

#[tokio::test]
async fn a_scope_needs_a_matching_package_epoch_and_a_finish_tool() {
    for (pinned, tools, message) in [
        (false, true, "no native packages"),
        (true, false, "scope_finish"),
    ] {
        let fixture = Fixture::new();
        let frozen = capture(&fixture, &SOURCE.replace("role: reviewer\n", ""));
        let command = preview(&frozen, "command");
        let provider = ScriptedProvider::new(Script::new());
        let engine = fixture
            .builder_with_resources(
                provider.clone(),
                fixture.fixture_tools(),
                tools,
                &[],
                None,
                pinned.then_some(&frozen),
            )
            .build();
        let handle = engine.open(start()).await.unwrap();
        let before = handle.reader().head().unwrap();
        let error = handle
            .invoke_typed_command(User, Scope, command, grants(&["change"]))
            .await
            .unwrap_err();
        assert!(error.message.contains(message), "{error:?}");
        assert_eq!(handle.reader().head().unwrap(), before);
        let state = replayed(&handle).await;
        assert!(state.context.stack().unwrap().is_empty());
        assert_eq!(state.grants.active().count(), 0);
        provider.assert_finished();
    }
}

#[tokio::test]
async fn an_attempt_grant_does_not_override_a_denial() {
    let fixture = Fixture::new();
    let frozen = capture(&fixture, &SOURCE.replace("role: reviewer\n", ""));
    let command = preview(&frozen, "command");
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call("denied", "change", json!({"record":"forbidden"})))
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("denied"))
                    .tool_call(
                        "done",
                        "scope_finish",
                        json!({"structured":{"passed":true}}),
                    ),
            )
            .turn(Turn::new().text("Done.")),
    );
    let mut scheduler = SchedulerConfig::default();
    scheduler
        .rules
        .push(Layer::Session, Rule::deny(ToolSelector::name("change")));
    let engine = fixture
        .builder_with_resources(
            provider.clone(),
            fixture.fixture_tools(),
            true,
            &[],
            None,
            Some(&frozen),
        )
        .permissions(scheduler)
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle
        .invoke_typed_command(User, Scope, command, grants(&["change", "scope_finish"]))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    assert!(!fixture.root.join("effects").exists());
    let state = replayed(&handle).await;
    assert!(state.context.stack().unwrap().is_empty());
    assert_eq!(state.grants.active().count(), 0);
}
