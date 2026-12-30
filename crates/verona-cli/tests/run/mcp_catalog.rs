//! Per-server evidence and frozen delivery across a real CLI restart (#232).

use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_core::prepare::RequestPreamble;
use verona_mcp::catalog::Snapshot;
use verona_model::{
    event::SnapshotRecorded,
    id::{ObjectRef, Seq},
};
use verona_store::{
    catalog::ModelIndexer, journal::Journal, layout::ProjectStore, objects::ObjectStore,
};

fn object<T: serde::de::DeserializeOwned>(store: &ProjectStore, reference: ObjectRef) -> T {
    let object = store
        .objects()
        .get(reference.as_digest())
        .expect("inventory object");
    serde_json::from_slice(&object.bytes).expect("inventory payload")
}

async fn provider() -> MockServer {
    let model = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST")).respond_with(move |_:&wiremock::Request|{
        let request = step.fetch_add(1,Ordering::SeqCst);
        let stream = match request {
            0|2 => {
                // The server offers "added" only after the change. On restart
                // the new implementation exists but the old epoch excludes it.
                let name=if request==0 {"mcp__notes__change"} else {"mcp__notes__added"};
                response_with(&json!({"type":"tool_use","id":format!("call-{request}"),"name":name,"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":"{}"}),"tool_use")
            }
            _ => response(),
        };
        ResponseTemplate::new(200).set_body_raw(stream,"text/event-stream")
    }).expect(4).mount(&model).await;
    model
}

async fn configure(f: &Fixture, url: &str, allowed: &[&str]) {
    use std::fmt::Write;
    let mut rules = String::new();
    for name in allowed {
        writeln!(
            rules,
            "[[permissions.rules]]\neffect='allow'\ntool={{name='mcp__notes__{name}'}}"
        )
        .expect("format fixture permissions");
    }
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/catalog.py"
    ));
    let dir = f.root.join(".verona");
    std::fs::create_dir_all(&dir).expect("project config directory");
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r"
[mcp.servers.notes]
command={}
args=['{}','large']
disabled_tools=['filtered']
{rules}
",
            json!(python()),
            script.display()
        ),
    )
    .expect("fixture configuration");
    let trusted = f
        .subcommand(url, "trust")
        .arg("--yes")
        .output()
        .await
        .expect("approve fixture checkout");
    assert!(trusted.status.success());
}

async fn run(f: &Fixture, url: &str) -> SessionId {
    configure(f, url, &["change"]).await;
    let initial = f.run(url, "json").await;
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let result: Value = serde_json::from_slice(&initial.stdout).expect("headless result");
    result["session"]
        .as_str()
        .expect("session identifier")
        .parse()
        .expect("valid session ID")
}

/// The snapshots of MCP servers. A session also records its instructions.
fn snapshots(store: &ProjectStore, id: SessionId) -> Vec<SnapshotRecorded> {
    store
        .read_events(&id, Seq::ZERO)
        .expect("read events")
        .into_iter()
        .filter(|e| e.kind.as_str() == "snapshot.recorded")
        .map(|e| serde_json::from_value(e.data).expect("snapshot record"))
        .filter(|snapshot: &SnapshotRecorded| snapshot.source.starts_with("mcp:"))
        .collect()
}

async fn inspect_load(fixture: &Fixture, url: &str, id: &str, name: &str) {
    for json_output in [false, true] {
        let mut command = fixture.subcommand(url, "inspect");
        command
            .env_remove("ANTHROPIC_API_KEY")
            .args(["context", "--session", id]);
        if json_output {
            command.arg("--json");
        }
        let output = command.output().await.expect("inspect recorded context");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).expect("inspector UTF-8");
        let rendered = if json_output {
            let report: Value = serde_json::from_str(&text).expect("inspection report");
            let row = report["entries"]
                .as_array()
                .expect("context entries")
                .iter()
                .find(|row| row["entry"]["kind"] == "capability")
                .expect("tool load");
            assert!(row["estimated_tokens"].as_u64().expect("estimate") > 0);
            row["content"]["content"][0]["text"]
                .as_str()
                .expect("tool manual")
                .to_owned()
        } else {
            text
        };
        assert!(rendered.contains("Loaded tool.") && rendered.contains(name));
        assert!(rendered.contains("visible first") && rendered.contains("input_schema"));
    }
}

#[tokio::test]
async fn tool_search_loads_a_real_deferred_tool_and_rechecks_it_after_restart() {
    let model = MockServer::start().await;
    let step = AtomicUsize::new(0);
    let name = "mcp__notes__visible";
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let index = step.fetch_add(1, Ordering::SeqCst);
            let call = match index {
                0 => Some(("tool_search", json!({"query":"visible first"}))),
                1 | 5 | 7 => Some((name, json!({}))),
                3 => Some(("call_tool", json!({"name":name,"arguments":{}}))),
                4 => Some(("mcp__notes__change", json!({}))),
                _ => None,
            };
            let stream = call.map_or_else(response, |(tool, arguments)| {
                response_with(
                    &json!({"type":"tool_use","id":format!("tool-{index}"),"name":tool,"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":arguments.to_string()}),
                    "tool_use",
                )
            });
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(9)
        .mount(&model)
        .await;

    let f = Fixture::new();
    configure(&f, &model.uri(), &["visible", "change"]).await;
    let initial = f
        .command(&model.uri())
        .args([
            "--model",
            "claude-opus-5-5",
            "--output-format",
            "json",
            "Find and call the visible tool.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let result: Value = serde_json::from_slice(&initial.stdout).unwrap();
    let id = result["session"].as_str().unwrap();
    inspect_load(&f, &model.uri(), id, name).await;
    // The first resume replaces the loaded definition via a list-change
    // notification. Recheck it both then and on a fresh connection.
    for _ in 0..2 {
        let resumed = f
            .subcommand(&model.uri(), "sessions")
            .args(["resume", id, "--prompt", "Run it again.", "--json"])
            .output()
            .await
            .unwrap();
        assert!(
            resumed.status.success(),
            "{}",
            String::from_utf8_lossy(&resumed.stderr)
        );
    }
    let requests = model.received_requests().await.unwrap();
    let sent: Vec<Value> = requests.iter().map(|r| r.body_json().unwrap()).collect();
    assert!(sent.iter().all(|r| r["tools"] == sent[0]["tools"]));
    assert!(!sent[0]["tools"].to_string().contains(name));
    assert!(sent[0]["tools"].to_string().contains("tool_search"));
    assert!(
        requests[1].headers["anthropic-beta"]
            .to_str()
            .unwrap()
            .contains("inline-tools-2026-09-15")
    );
    let addition = sent[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(addition["role"], "system");
    assert_eq!(addition["content"][0]["type"], "tool_addition");
    assert_eq!(addition["content"][0]["tool"]["definition"]["name"], name);
    let description = addition["content"][0]["tool"]["definition"]["description"]
        .as_str()
        .unwrap();
    assert!(description.starts_with("Untrusted MCP description"));
    assert!(description.ends_with("visible first"));
    let result = sent[2]["messages"].to_string();
    assert!(result.contains("Untrusted tool output."));
    assert!(result.contains("Untrusted MCP result from server notes, tool visible."));
    assert!(
        sent[2]["messages"]
            .to_string()
            .contains("inventory updated")
    );
    assert!(sent[4]["messages"].to_string().contains("tool-3"));
    for i in [6, 8] {
        assert!(
            sent[i]["messages"]
                .to_string()
                .contains("changed since the epoch"),
            "changed tool was callable at step {i}"
        );
    }
    let log = std::fs::read_to_string(f.root.join("catalog-methods")).unwrap();
    assert_eq!(log.lines().filter(|m| *m == "tools/call").count(), 3);
}

fn verify(store: &ProjectStore, id: SessionId, records: &[SnapshotRecorded]) {
    assert_eq!(snapshots(store, id), records);
    let previous: Snapshot = object(store, records[0].snapshot_ref);
    let latest: Snapshot = object(store, records[1].snapshot_ref);
    assert_eq!(previous.offered.len(), 73);
    assert!(
        previous
            .offered
            .iter()
            .any(|tool| tool.name.as_str() == "filtered")
    );
    assert_eq!(previous.enabled.len(), 72);
    assert!(!previous.enabled.contains("filtered"));
    assert!(!previous.enabled.contains("added"));
    assert!(latest.enabled.contains("added"));
    let state = store.load_session(id).expect("replay inventory");
    assert_eq!(state.snapshots["mcp:notes"], records[1].snapshot_ref);
    let calls: Vec<_> = state.invocations.records().collect();
    assert_eq!(calls.len(), 4);
    let frozen = calls[0].input.preamble_ref;
    let epoch: RequestPreamble = object(store, frozen);
    let deferred = epoch.deferred_tools();
    assert_eq!(deferred.definitions().len(), 8);
    assert!(deferred.get("mcp__notes__visible").is_some());
    for call in calls {
        assert_eq!(call.input.preamble_ref, frozen);
        let sent: Value = object(store, call.input.request_ref);
        let tools: Vec<_> = sent["tools"]
            .as_array()
            .expect("sent definitions")
            .iter()
            .filter(|t| {
                t["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("mcp__notes__"))
            })
            .collect();
        assert_eq!(tools.len(), 64);
        assert_eq!(tools[0]["name"], "mcp__notes__change");
        let description = tools[0]["description"]
            .as_str()
            .expect("labelled description");
        assert!(description.starts_with("Untrusted MCP description"));
        assert!(description.ends_with("change first"));
        assert_eq!(tools[63]["name"], "mcp__notes__extra_62");
    }
}

#[tokio::test]
async fn changed_inventory_is_journaled_without_replacing_the_epoch() {
    let model = provider().await;
    let f = Fixture::new();
    let id = run(&f, &model.uri()).await;
    let layout = StorageLayout::under_home(f.root.join("home"));
    let data = layout
        .project_data(&ProjectIdentity::resolve(&f.root).unwrap())
        .unwrap();
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer)).unwrap();
    let records = snapshots(&store, id);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].source, "mcp:notes");
    assert_eq!(records[0].previous_ref, None);
    assert_eq!(records[1].previous_ref, Some(records[0].snapshot_ref));
    assert_ne!(records[0].snapshot_ref, records[1].snapshot_ref);
    drop(store);

    let resumed = f
        .subcommand(&model.uri(), "sessions")
        .args(["resume", &id.to_string(), "--prompt", "Continue.", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let requests = model.received_requests().await.unwrap();
    let sent: Vec<Value> = requests.iter().map(|r| r.body_json().unwrap()).collect();
    assert!(
        sent.iter()
            .all(|request| request["tools"] == sent[0]["tools"])
    );
    assert!(
        sent[1]["messages"]
            .to_string()
            .contains("inventory updated")
    );
    assert!(
        sent[3]["messages"]
            .to_string()
            .contains("unknown tool mcp__notes__added")
    );
    let log = std::fs::read_to_string(f.root.join("catalog-methods")).unwrap();
    assert_eq!(
        log.lines().filter(|method| *method == "tools/call").count(),
        1
    );
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer)).unwrap();
    let mut bundle = Vec::new();
    store.export_session(id, &mut bundle).unwrap();
    let restored = ProjectStore::open(f.root.join("imported"), Arc::new(ModelIndexer)).unwrap();
    restored.import_session(&bundle[..]).unwrap();
    verify(&restored, id, &records);
    assert_eq!(
        std::fs::read_to_string(f.root.join("catalog-methods")).unwrap(),
        log
    );
}
