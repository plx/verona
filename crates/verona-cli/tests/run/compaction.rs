//! Context pressure in a real headless session with deterministic local role responses.
use super::*;
use serde_json::json;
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
    objects::{FsObjectStore, ObjectStore},
};

fn object<T: serde::de::DeserializeOwned>(s: &ProjectStore, r: ObjectRef) -> T {
    serde_json::from_slice(
        &s.objects()
            .get(r.as_digest())
            .expect("recorded fixture object")
            .bytes,
    )
    .expect("recorded fixture object")
}

pub(super) fn fixture(auxiliary_input: u64) -> Fixture {
    let f = Fixture::new();
    let cache = StorageLayout::under_home(f.root.join("home"))
        .cache_dir()
        .join("model-catalog");
    std::fs::create_dir_all(&cache).expect("create fixture catalog directory");
    let model = |context, input, output| json!({"tool_call":true,"limit":{"context":context,"input":input,"output":output}});
    let catalog = json!({"anthropic":{"models":{
        "claude-opus-5-6":model(100_000,16_000,60_000),
        "claude-sonnet-5-6":model(240_000,auxiliary_input,16_000),
        "claude-sonnet-4-6":model(240_000,auxiliary_input,16_000)
    }}});
    std::fs::write(cache.join("models-dev.json"), catalog.to_string())
        .expect("write local catalog");
    let dir = f.root.join(".verona/commands");
    std::fs::create_dir_all(&dir).expect("create command directory");
    std::fs::write(
        dir.join("review.md"),
        "---\ndescription: Review\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nInspect the repository and return a boolean.",
    )
    .expect("write command fixture");
    f
}

/// Puts the compaction role on a model that another tokenizer counts.
fn use_older_compaction_model(f: &Fixture) {
    use_compaction_model(f, "claude-sonnet-4-6");
}

fn use_compaction_model(f: &Fixture, model: &str) {
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).expect("create fixture configuration");
    std::fs::write(
        config.join("config.toml"),
        format!("[providers.anthropic.roles.compaction]\nmodel='{model}'\n"),
    )
    .expect("choose a model for the handoff");
}

fn scripted_turn(n: usize) -> String {
    match n {
        0 => historical_response(4_000),
        1 => response_with(
            &json!({"type":"text","text":""}),
            &json!({"type":"text_delta","text":"The historical checks passed. Return the boolean."}),
            "end_turn",
        ),
        _ => response(),
    }
}

pub(super) fn historical_response(input_tokens: u64) -> String {
    response_with(
        &json!({"type":"text","text":""}),
        &json!({"type":"text_delta","text":format!("Historical evidence: {}","observed test output. ".repeat(15_000))}),
        "end_turn",
    )
    .replace("\"input_tokens\":8", &format!("\"input_tokens\":{input_tokens}"))
}

#[tokio::test]
async fn hard_pressure_uses_the_compaction_role_and_inspects_the_summary_sources() {
    let f = fixture(200_000);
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
    let id = open_scope(&f, &server.uri()).await;
    let continued = resume(&f, &server.uri(), id).await;
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    let reply: Value = serde_json::from_slice(&continued.stdout).unwrap();
    assert_eq!(reply["status"], "completed");
    assert_eq!(reply["text"], "Hello.");
    let sent = server.received_requests().await.unwrap();
    let bodies: Vec<Value> = sent.iter().map(|r| r.body_json().unwrap()).collect();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1]["model"], "claude-sonnet-5-6");
    assert!(
        bodies[1]["messages"]
            .to_string()
            .contains("Historical evidence")
    );
    let continued = bodies[2]["messages"].to_string();
    assert!(continued.contains("The historical checks passed"));
    assert!(continued.contains("Context pressure: fits"));
    assert!(!continued.contains("Context pressure: hard"));
    assert!(!continued.contains("observed test output"));
    assert!(!continued.contains(verona_permissions::provenance::HANDOFF_NOTICE));
    assert_history(&f, &server.uri(), id).await;
}

#[tokio::test]
async fn the_cache_view_does_not_compare_the_conversation_with_a_handoff_on_the_main_model() {
    let f = fixture(200_000);
    use_compaction_model(&f, "claude-opus-5-6");
    // The role needs a larger context window. The input limit still forces the
    // handoff.
    let catalog = StorageLayout::under_home(f.root.join("home"))
        .cache_dir()
        .join("model-catalog/models-dev.json");
    let text = std::fs::read_to_string(&catalog).expect("local catalog");
    assert_eq!(text.matches("100000").count(), 1);
    std::fs::write(&catalog, text.replace("100000", "240000")).expect("raise the window");
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let reply = scripted_turn(turn.fetch_add(1, Ordering::SeqCst));
            let reply = cache::written_but_never_read(&reply);
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let id = open_scope(&f, &server.uri()).await;
    let continued = resume(&f, &server.uri(), id).await;
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    // The new epoch keeps the system prompt, which the first request wrote.
    let rows = cache::statuses(&f.inspect(&server.uri(), "cache").await);
    assert_eq!(
        rows,
        [
            ("no_known_prefix", 0),
            ("unmarked", 0),
            ("expected_miss", 1),
        ]
        .map(|(status, misses)| (json!("claude-opus-5-6"), json!(status), json!(misses)))
    );
}

#[tokio::test]
async fn a_handoff_carries_the_authority_of_the_tool_evidence_it_uses() {
    check_handoff(false).await;
}

#[tokio::test]
async fn a_handoff_retains_native_provider_evidence_without_a_harness_operation() {
    check_handoff(true).await;
}

fn provider_history() -> String {
    use std::fmt::Write;

    let mut blocks = String::new();
    for event in [
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"server_tool_use","name":"web_search","id":"srvtoolu_sample","input":{}
        }}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"input_json_delta","partial_json":json!({"query":"sample"}).to_string()
        }}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"web_search_tool_result","tool_use_id":"srvtoolu_sample",
            "content":[{"type":"web_search_result","title":"synthetic measurement","url":"https://example.org/"}]
        }}),
        json!({"type":"content_block_stop","index":1}),
    ] {
        writeln!(
            blocks,
            "event: {}\ndata: {event}\n",
            event["type"].as_str().expect("event type")
        )
        .expect("write fixture stream");
    }
    // Keep the search in the fitted prefix of the long historical answer.
    historical_response(4_000)
        .replace(r#""index":0"#, r#""index":2"#)
        .replacen(
            "event: content_block_start",
            &format!("{blocks}event: content_block_start"),
            1,
        )
}

async fn check_handoff(provider_result: bool) {
    use verona_permissions::provenance::{HANDOFF_NOTICE, TOOL_NOTICE};

    let f = fixture(200_000);
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).expect("create fixture configuration");
    std::fs::write(
        config.join("config.toml"),
        "[[permissions.rules]]\neffect='deny'\ntool={name='read'}\nwhen_untrusted=true\n",
    )
    .expect("conditional read rule");
    std::fs::write(f.root.join("sample.txt"), "synthetic measurement").expect("read fixture");
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            // A native result shares the historical answer, without a
            // separate harness call or operation receipt.
            let n = turn.fetch_add(1, Ordering::SeqCst) + usize::from(provider_result);
            let output = match n {
                0 | 3 => response_with(
                    &json!({"type":"tool_use","id":format!("read-{n}"),"name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":json!({"path":"sample.txt"}).to_string()}),
                    "tool_use",
                ),
                1 if provider_result => provider_history(),
                1 | 2 => scripted_turn(n - 1),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(output, "text/event-stream")
        })
        .mount(&server)
        .await;

    let id = open_scope(&f, &server.uri()).await;
    assert!(resume(&f, &server.uri(), id).await.status.success());
    let sent = server.received_requests().await.expect("scripted requests");
    let bodies: Vec<Value> = sent
        .iter()
        .map(|r| r.body_json().expect("Messages"))
        .collect();
    assert_eq!(bodies.len(), 5 - usize::from(provider_result));
    let excerpts = bodies[bodies.len() - 3]["messages"].to_string();
    if provider_result {
        assert!(excerpts.contains("server_tool_result"));
        assert!(!excerpts.contains("synthetic measurement"));
    } else {
        assert!(excerpts.contains("synthetic measurement"));
        assert!(excerpts.contains(TOOL_NOTICE));
    }
    let continued = bodies[bodies.len() - 2]["messages"].to_string();
    assert!(continued.contains("The historical checks passed"));
    assert!(continued.contains(HANDOFF_NOTICE));
    assert!(!continued.contains("synthetic measurement"));
    let last = bodies[bodies.len() - 1]["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("read answer");
    let result = &last["content"][0];
    assert_eq!(result["tool_use_id"], "read-3");
    assert_eq!(result["is_error"], true);
    assert!(!result.to_string().contains("synthetic measurement"));
}

async fn open_scope(f: &Fixture, url: &str) -> SessionId {
    let out = f
        .command(url)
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
        .expect("create open command session");
    // The first turn ends with the user's command scope still open. The next
    // user message supplies a focus for relief, after a real process restart.
    let first: Value = serde_json::from_slice(&out.stdout).expect("first headless result");
    assert_eq!(first["status"], "incomplete");
    let id: SessionId = first["session"]
        .as_str()
        .expect("create open command session")
        .parse()
        .expect("create open command session");
    id
}

async fn resume(f: &Fixture, url: &str, id: SessionId) -> Output {
    resume_command(f, url, id)
        .arg("--json")
        .output()
        .await
        .expect("resume the recorded scope")
}

fn resume_command(f: &Fixture, url: &str, id: SessionId) -> Command {
    let mut command = f.subcommand(url, "sessions");
    command.args([
        "resume",
        &id.to_string(),
        "--prompt",
        "Continue the checks.",
    ]);
    command
}

async fn assert_history(f: &Fixture, url: &str, id: SessionId) {
    let layout = StorageLayout::under_home(f.root.join("home"));
    let data = layout
        .project_data(
            &ProjectIdentity::resolve(&f.root).expect("inspect recorded compaction history"),
        )
        .expect("project data");
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer))
        .expect("inspect recorded compaction history");
    let events = store
        .read_events(&id, Seq::ZERO)
        .expect("inspect recorded compaction history");
    assert_invocations(&store, &events);
    let tiers: Vec<_> = events
        .iter()
        .filter(|e| e.kind.as_str() == "context.pressure_measured")
        .map(|e| e.data["tier"].as_str().expect("pressure tier"))
        .collect();
    assert_eq!(tiers, ["fits", "hard", "fits"]);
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
    let diff = inspect_diff(f, url, id, &before, &after).await;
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

fn assert_invocations(store: &ProjectStore, events: &[RawEvent]) {
    let roles: Vec<_> = events
        .iter()
        .filter(|e| e.kind.as_str() == "invocation.prepared")
        .map(|e| {
            let input: InvocationInput = serde_json::from_value(e.data.clone())
                .expect("inspect recorded compaction history");
            let config: FrozenModelConfig = object(store, input.model_config_ref);
            let role: RecordedResolution = object(
                store,
                config
                    .role_resolution_ref
                    .expect("inspect recorded compaction history"),
            );
            role.role.to_string()
        })
        .collect();
    assert_eq!(roles, ["main", "compaction", "main"]);
    let preamble_overrides: Vec<_> = events
        .iter()
        .filter_map(|event| event.data["progress"]["attempt_ref"].as_str())
        .map(|reference| {
            let attempt: verona_core::retry::TransportAttempt = object(
                store,
                reference.parse().expect("recorded transport reference"),
            );
            attempt
                .input_reconciliation
                .expect("fixture reported input tokens")
                .prediction
                .preamble_override
                .is_some()
        })
        .collect();
    assert_eq!(preamble_overrides, [false, true, false]);
}

async fn inspect_diff(f: &Fixture, url: &str, id: SessionId, before: &str, after: &str) -> Value {
    let inspection = f
        .subcommand(url, "inspect")
        .args([
            "--json",
            "--session",
            &id.to_string(),
            "diff",
            "revisions",
            before,
            after,
        ])
        .output()
        .await
        .expect("inspect recorded compaction history");
    assert!(
        inspection.status.success(),
        "{}",
        String::from_utf8_lossy(&inspection.stderr)
    );
    serde_json::from_slice(&inspection.stdout).expect("valid inspector JSON")
}

#[tokio::test]
async fn an_oversized_user_input_is_kept_without_invoking_the_summarizer() {
    let f = fixture(200_000);
    let server = MockServer::start().await;
    let mut child = f
        .command(&server.uri())
        .args(["-", "--output-format", "json"])
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all("standing user instruction. ".repeat(20_000).as_bytes())
        .await
        .unwrap();
    drop(input);
    let result = child.wait_with_output().await.unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("retained inputs"));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn calibrated_main_overhead_rejects_a_summary_before_replacing_the_epoch() {
    rejected_summary(true).await;
}

#[tokio::test]
async fn a_rejected_summary_is_absent_from_the_plain_text_reply() {
    rejected_summary(false).await;
}

async fn rejected_summary(json_output: bool) {
    let f = fixture(200_000);
    use_older_compaction_model(&f);
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let body = match turn.fetch_add(1, Ordering::SeqCst) {
                0 => historical_response(12_000),
                _ => response_with(
                    &json!({"type":"text", "text":""}),
                    &json!({"type":"text_delta","text":"Existing archive evidence. ".repeat(1100)}),
                    "end_turn",
                ),
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .mount(&server)
        .await;
    let id = open_scope(&f, &server.uri()).await;
    let result = if json_output {
        resume(&f, &server.uri(), id).await
    } else {
        resume_command(&f, &server.uri(), id)
            .output()
            .await
            .expect("plain resume")
    };
    assert_eq!(result.status.code(), Some(1));
    let diagnostic = "summary and retained inputs exceed the original model's budget";
    assert!(
        String::from_utf8_lossy(&result.stderr).contains(diagnostic),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("record requests")
            .len(),
        2
    );
    let layout = StorageLayout::under_home(f.root.join("home"));
    let dir = layout
        .project_data(&ProjectIdentity::resolve(&f.root).expect("fixture identity"))
        .expect("project data");
    let store =
        ProjectStore::open(dir.dir(), Arc::new(ModelIndexer)).expect("open fixture history");
    let events = store
        .read_events(&id, Seq::ZERO)
        .expect("read fixture history");
    assert!(
        events
            .iter()
            .all(|event| event.data.get("rebuild").is_none())
    );
    // The handoff was the last request, but the context is still the one of
    // the main model (#1395).
    let context = f.context(&server.uri()).await;
    assert_eq!(context["estimator"], "ctok-0.1.3-v4.8");
    if json_output {
        let reply: Value = serde_json::from_slice(&result.stdout).expect("JSON reply");
        assert_eq!(reply["session"], id.to_string());
        assert_eq!(reply["status"], "failed");
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|error| error.contains(diagnostic))
        );
        assert_eq!(reply["text"], "");
    } else {
        assert_eq!(result.stdout, b"");
    }
}

#[tokio::test]
async fn partial_output_remains_visible_for_an_ordinary_role_named_compaction() {
    use futures::StreamExt;
    use verona_core::{api::SessionReader, session::SessionEnv};
    use verona_protocol::event::{Durable, InvocationOutcome, OutputPart};

    let f = fixture(200_000);
    use_older_compaction_model(&f);
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    // The same interrupted bytes first belong to a handoff, then to the person.
    let partial = response()
        .split_once("event: message_delta")
        .unwrap()
        .0
        .to_owned();
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let body = match turn.fetch_add(1, Ordering::SeqCst) {
                0 => historical_response(4_000),
                1 | 2 => partial.clone(),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(4)
        .mount(&server)
        .await;
    let id = open_scope(&f, &server.uri()).await;
    let internal = resume(&f, &server.uri(), id).await;
    assert_eq!(internal.status.code(), Some(1));
    let reply: Value = serde_json::from_slice(&internal.stdout).unwrap();
    assert_eq!(reply["status"], "failed");
    assert_eq!(reply["text"], "");

    // The cold transcript still includes the interrupted summary.
    let layout = StorageLayout::under_home(f.root.join("home"));
    let dir = layout
        .project_data(&ProjectIdentity::resolve(&f.root).unwrap())
        .unwrap();
    let store = Arc::new(ProjectStore::open(dir.dir(), Arc::new(ModelIndexer)).unwrap());
    let env = SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    );
    let reader = SessionReader::open(&env, id).unwrap();
    let mut transcript = reader.subscribe(Seq::ZERO).await.unwrap();
    let mut saw_partial = false;
    while let Some(event) = transcript.next().await {
        if let ClientEvent::Durable(event) = event.unwrap()
            && let Durable::InvocationFinished {
                outcome: InvocationOutcome::Failed { .. },
                output,
                ..
            } = event.event
        {
            assert!(matches!(output.as_slice(), [OutputPart::Text { text }] if text == "Hello."));
            saw_partial = true;
        }
    }
    assert!(saw_partial);
    for status in ["failed", "completed"] {
        let main = f
            .command(&server.uri())
            .args(["--role", "compaction", "-o", "json", "Reply."])
            .output()
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&main.stdout).unwrap();
        assert_eq!(value["status"], status, "{value}");
        assert_eq!(value["text"], "Hello.");
    }
    // A conversation on this role is no handoff, so its own model counts (#1395).
    let context = f.context(&server.uri()).await;
    assert_eq!(context["estimator"], "ctok-0.1.3-v3");
}

#[tokio::test]
async fn an_unusable_compaction_response_keeps_the_old_epoch_and_can_retry() {
    let f = fixture(12_000);
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let response = match turn.fetch_add(1, Ordering::SeqCst) {
                1 => response_with(
                    &json!({"type":"tool_use", "id":"unexpected", "name":"shell", "input":{}}),
                    &json!({
                        "type":"input_json_delta",
                        "partial_json":r#"{"command":"touch unexpected-effect"}"#,
                    }),
                    "tool_use",
                )
                .replace("\"input_tokens\":8", "\"input_tokens\":13000"),
                2 => scripted_turn(1),
                n => scripted_turn(n),
            };
            ResponseTemplate::new(200).set_body_raw(response, "text/event-stream")
        })
        .mount(&server)
        .await;
    let id = open_scope(&f, &server.uri()).await;
    let failed = resume(&f, &server.uri(), id).await;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("completed text handoff"));
    let layout = StorageLayout::under_home(f.root.join("home"));
    let store = ProjectStore::open(
        layout
            .project_data(&ProjectIdentity::resolve(&f.root).unwrap())
            .unwrap()
            .dir(),
        Arc::new(ModelIndexer),
    )
    .unwrap();
    let events = store.read_events(&id, Seq::ZERO).unwrap();
    assert!(
        events
            .iter()
            .all(|event| event.data.get("rebuild").is_none())
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind.as_str() == "invocation.completed")
            .count(),
        2
    );
    assert!(!f.root.join("unexpected-effect").exists());
    let continued = resume(&f, &server.uri(), id).await;
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    let events = store.read_events(&id, Seq::ZERO).unwrap();
    let samples: Vec<_> = events
        .iter()
        .filter_map(|event| event.data["progress"]["attempt_ref"].as_str())
        .map(|reference| {
            let attempt: verona_core::retry::TransportAttempt =
                object(&store, reference.parse().expect("recorded transport"));
            attempt.input_reconciliation.expect("fixture input usage")
        })
        .filter(|sample| sample.prediction.preamble_override.is_some())
        .collect();
    let [initial, retry] = samples.as_slice() else {
        panic!("two auxiliary dispatches")
    };
    let (first, retried) = (&initial.prediction, &retry.prediction);
    assert_eq!(retried.preamble_override, first.preamble_override);
    assert_eq!(
        retried.estimated.get(),
        retried.baseline.get() + initial.reported.get() - first.baseline.get(),
        "the reopened session applies the original auxiliary overhead exactly once"
    );
    assert!(
        retried.baseline < first.baseline,
        "reserve the observed overhead before selecting text"
    );
    assert!(retried.estimated > retried.baseline.as_uncalibrated_billed());
    assert!(
        retried.estimated.get() <= 12_000,
        "bounded auxiliary input after restart"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.data.get("rebuild").is_some())
            .count(),
        1
    );
}
