//! Context pressure in a real headless session with deterministic local role responses.
use super::*;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_core::{prepare::FrozenModelConfig, roles::RecordedResolution};
use verona_model::{
    id::{ObjectRef, Seq},
    invocation::InvocationInput,
    rebuild::Method,
    transition::ContextTransition,
};
use verona_store::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    objects::{Digest, ObjectStore},
};

fn object<T: serde::de::DeserializeOwned>(s: &ProjectStore, r: ObjectRef) -> T {
    serde_json::from_slice(
        &s.objects()
            .get(&Digest::from_bytes(*r.digest()))
            .expect("recorded fixture object")
            .bytes,
    )
    .expect("recorded fixture object")
}

fn fixture() -> Fixture {
    let f = Fixture::new();
    let cache = StorageLayout::under_home(f.0.join("home"))
        .cache_dir()
        .join("model-catalog");
    std::fs::create_dir_all(&cache).expect("create fixture catalog directory");
    let model = |context, input, output| json!({"tool_call":true,"limit":{"context":context,"input":input,"output":output}});
    let catalog = json!({"anthropic":{"models":{
        "claude-opus-5-5":model(100_000,16_000,60_000),
        "claude-sonnet-5-5":model(240_000,200_000,16_000)
    }}});
    std::fs::write(cache.join("models-dev.json"), catalog.to_string())
        .expect("write local catalog");
    let dir = f.0.join(".verona/commands");
    std::fs::create_dir_all(&dir).expect("create command directory");
    std::fs::write(dir.join("review.md"),"---\ndescription: Review\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nInspect the repository and return a boolean.").expect("write command fixture");
    f
}

fn scripted_turn(n: usize) -> String {
    match n {
        0 => response_with(
            &json!({"type":"text","text":""}),
            &json!({"type":"text_delta","text":format!("Historical evidence: {}","observed test output. ".repeat(15_000))}),
            "end_turn",
        ),
        1 => response_with(
            &json!({"type":"text","text":""}),
            &json!({"type":"text_delta","text":"The historical checks passed. Return the boolean."}),
            "end_turn",
        ),
        _ => response(),
    }
}

#[tokio::test]
async fn hard_pressure_uses_the_compaction_role_and_inspects_the_summary_sources() {
    let f = fixture();
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_raw(
                scripted_turn(turn.fetch_add(1, Ordering::SeqCst)),
                "text/event-stream",
            )
        })
        .mount(&server)
        .await;
    let out = f
        .command(&server.uri())
        .args([
            "--command",
            "review",
            "--command-grant",
            "scope_finish",
            "--output-format",
            "json",
        ])
        .output()
        .await
        .unwrap();
    // The first turn ends with the user's command scope still open. The next
    // user message supplies a focus for relief, after a real process restart.
    let first: Value = serde_json::from_slice(&out.stdout).expect("first headless result");
    assert_eq!(first["status"], "incomplete");
    let id: SessionId = first["session"].as_str().unwrap().parse().unwrap();
    let continued = f
        .subcommand(&server.uri(), "sessions")
        .args([
            "resume",
            &id.to_string(),
            "--prompt",
            "Continue the checks.",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    assert!(String::from_utf8_lossy(&continued.stdout).contains("Hello."));
    let sent = server.received_requests().await.unwrap();
    let bodies: Vec<Value> = sent.iter().map(|r| r.body_json().unwrap()).collect();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["model"], "claude-sonnet-5-5");
    assert!(
        bodies[1]["messages"]
            .to_string()
            .contains("Historical evidence")
    );
    let continued = bodies[2]["messages"].to_string();
    assert!(continued.contains("The historical checks passed"));
    assert!(!continued.contains("observed test output"));
    assert_history(&f, &server.uri(), id).await;
}

async fn assert_history(f: &Fixture, url: &str, id: SessionId) {
    let layout = StorageLayout::under_home(f.0.join("home"));
    let data = layout.project_data(
        &ProjectIdentity::resolve(&f.0).expect("inspect recorded compaction history"),
    );
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer))
        .expect("inspect recorded compaction history");
    let events = store
        .read_events(&id, Seq::ZERO)
        .expect("inspect recorded compaction history");
    let roles: Vec<_> = events
        .iter()
        .filter(|e| e.kind.as_str() == "invocation.prepared")
        .map(|e| {
            let input: InvocationInput = serde_json::from_value(e.data.clone())
                .expect("inspect recorded compaction history");
            let config: FrozenModelConfig = object(&store, input.model_config_ref);
            let role: RecordedResolution = object(
                &store,
                config
                    .role_resolution_ref
                    .expect("inspect recorded compaction history"),
            );
            role.role.to_string()
        })
        .collect();
    assert_eq!(roles, ["main", "compaction", "main"]);
    let pressure = events
        .iter()
        .find(|e| e.kind.as_str() == "context.pressure_measured")
        .expect("inspect recorded compaction history");
    assert_eq!(pressure.data["tier"], "hard");
    let event = events
        .iter()
        .find(|e| e.data.get("rebuild").is_some())
        .expect("inspect recorded compaction history");
    let t: ContextTransition =
        serde_json::from_value(event.data.clone()).expect("inspect recorded compaction history");
    assert_eq!(
        event
            .attribution
            .as_ref()
            .expect("inspect recorded compaction history")
            .policy_id
            .as_ref()
            .expect("inspect recorded compaction history")
            .name(),
        "context.pressure_handoff"
    );
    assert!(
        t.cost
            .as_ref()
            .expect("inspect recorded compaction history")
            .tokens_billed_again
            > 0
    );
    assert_eq!(t.opened.len(), 1);
    assert_eq!(t.opened[0].continues, Some(t.closed[0].attempt_id));
    let rec = t
        .rebuild
        .as_ref()
        .expect("inspect recorded compaction history");
    assert!(rec.focus_ref.is_some());
    let summary = rec
        .derivation
        .iter()
        .find(|d| d.how == Method::Authored)
        .expect("inspect recorded compaction history");
    let before = t
        .revision
        .previous_head
        .expect("inspect recorded compaction history")
        .to_string();
    let after = t.revision.id.to_string();
    let inspection = f
        .subcommand(url, "inspect")
        .args([
            "--json",
            "--session",
            &id.to_string(),
            "diff",
            "revisions",
            &before,
            &after,
        ])
        .output()
        .await
        .expect("inspect recorded compaction history");
    assert!(
        inspection.status.success(),
        "{}",
        String::from_utf8_lossy(&inspection.stderr)
    );
    let diff: Value =
        serde_json::from_slice(&inspection.stdout).expect("inspect recorded compaction history");
    let replaced = diff["replacements"]
        .as_array()
        .expect("inspect recorded compaction history")
        .iter()
        .find(|r| r["kind"] == "authored")
        .expect("inspect recorded compaction history");
    assert_eq!(
        replaced["before"],
        json!(summary.from.iter().map(|r| r.entry_id).collect::<Vec<_>>())
    );
    assert_eq!(replaced["after"], json!([summary.entry]));
}
