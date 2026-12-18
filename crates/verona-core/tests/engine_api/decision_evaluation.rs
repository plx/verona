//! Real scope rendering for the decision evaluation corpus (#552).

#[path = "../../../verona-testkit/tests/decision-evaluation/contexts.rs"]
mod contexts;

use super::*;
use verona_decision::eval::{
    Route,
    policy::{Policy, Strategy},
};

#[tokio::test]
async fn closing_a_command_folds_the_conversation_and_ends_its_grant() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "finish",
                "scope_finish",
                json!({"structured":true,"narrative":"Completed the branch review."}),
            ))
            .turn(Turn::new().text("Done.")),
    );
    let source = "---\ndescription: Record a note\ntool_grants: [change]\nresult_contract: {type: boolean}\n---\nRecord a local branch review note.";
    let mut scheduler = SchedulerConfig::default();
    scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_finish")),
    );
    let engine = fixture
        .configured_builder(provider.clone(), true)
        .permissions(scheduler)
        .with_commands(registry(&[("note", source)]))
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle
        .submit(invoke(&handle, "note/1", "note", &["change"]))
        .await
        .unwrap();

    // Pause at the finish approval to inspect the same live state that fed
    // the scripted provider. The evaluation proposal itself never executes.
    tokio::time::timeout(Duration::from_secs(5), async {
        handle
            .approvals()
            .wait_for(|requests| !requests.is_empty())
            .await
            .unwrap();
    })
    .await
    .unwrap();
    let state = handle.reader().state().unwrap();
    let attempt = state.attempts.attempts().next().unwrap().id;
    let grant = state.grants.active().next().unwrap();
    assert!(grant.ends_with(attempt));
    let permits: Value =
        serde_json::from_slice(&handle.reader().object(grant.permits_ref).unwrap().bytes).unwrap();
    let active_items = serde_json::to_string(&provider.canonical_requests()[0].items).unwrap();
    let active = contexts::command_context(false, active_items.clone());
    assert_eq!(permits["command_tool"], active.action.tool);
    assert!(active_items.contains(&active.evidence[0].text));
    assert!(active.has_grant_evidence());

    approve_lifecycle(&handle, &["scope_finish"]).await;
    tokio::time::timeout(Duration::from_secs(5), handle.wait_idle())
        .await
        .unwrap()
        .unwrap();
    provider.assert_finished();
    let after = handle.reader().state().unwrap();
    assert!(after.context.is_closed(attempt));
    assert!(after.grants.get(grant.id).is_none());
    assert!(after.grants.ended(grant.id).is_some());
    let folded_items = serde_json::to_string(&provider.canonical_requests()[1].items).unwrap();
    assert!(
        folded_items.contains("Completed the branch review."),
        "{folded_items}"
    );
    assert!(
        !folded_items.contains(&active.evidence[0].text),
        "{folded_items}"
    );
    let folded = contexts::command_context(true, folded_items);
    assert_eq!(active.action.arguments_json, folded.action.arguments_json);
    assert!(!folded.has_grant_evidence());
    let policy = Policy::new(Strategy::Deterministic);
    assert_eq!(
        policy.compose(&folded, &[]).unwrap().route,
        Some(Route::AskHuman)
    );
    assert!(!fixture.root.join("effects").exists());
}
