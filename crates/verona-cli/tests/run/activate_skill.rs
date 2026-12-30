//! Exercise `load_skill`, skill-relative reads and normal shell permission checks over real HTTP.
#[cfg(unix)]
#[path = "skill_grants.rs"]
mod grants;
use super::*;
use std::{
    fmt::Write as _,
    sync::atomic::{AtomicUsize, Ordering},
};

pub(super) fn calls(items: &[(&str, &str, Value)]) -> String {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"activation","model":"claude-opus-5-6","role":"assistant","content":[],"usage":{"input_tokens":10,"output_tokens":1}}}),
    ];
    for (index, (id, name, args)) in items.iter().enumerate() {
        events.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}));
        events.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":args.to_string()}}));
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":12}}));
    events.push(json!({"type":"message_stop"}));
    let mut out = String::new();
    for event in events {
        writeln!(
            out,
            "event: {}\ndata: {event}\n",
            event["type"].as_str().expect("event type")
        )
        .expect("write SSE");
    }
    out
}

fn fixture() -> Fixture {
    let f = Fixture::new();
    for name in ["guide", "extra"] {
        let dir = f.root.join(".verona/skills").join(name);
        std::fs::create_dir_all(dir.join("references")).expect("create package");
        std::fs::write(dir.join("SKILL.md"),format!("---\nname: {name}\ndescription: Package {name}.\n---\nSecret activation body for {name}.\n")).expect("write manifest");
    }
    let dir = f.root.join(".verona/skills/guide");
    std::fs::write(
        dir.join("references/data.txt"),
        "Immutable observation from bundle.",
    )
    .expect("write bundled reference");
    std::fs::create_dir(dir.join("scripts")).expect("create scripts");
    std::fs::write(
        dir.join("scripts/check.sh"),
        "printf 'ran bundled check' > skill-effect\n",
    )
    .expect("write script");
    f
}

fn tool_result<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["messages"]
        .as_array()
        .expect("wire messages")
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .expect("recorded result")
}

#[cfg(unix)]
#[tokio::test]
async fn grouped_activations_load_once_and_bundled_reads_and_scripts_use_normal_tools() {
    let f = fixture();
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let stream = match turn.fetch_add(1, Ordering::SeqCst) {
                0 => calls(&[
                    ("first", "load_skill", json!({"name":"guide"})),
                    ("ordinary", "read", json!({"path":"AGENTS.md"})),
                    ("extra", "load_skill", json!({"name":"extra"})),
                    ("again", "load_skill", json!({"name":"guide"})),
                ]),
                1 => calls(&[
                    (
                        "file",
                        "read",
                        json!({"path":"skill://guide/references/data.txt"}),
                    ),
                    (
                        "wide",
                        "read",
                        json!({"path":"skill://\u{ff47}\u{ff55}\u{ff49}\u{ff44}\u{ff45}/references/data.txt"}),
                    ),
                    (
                        "invalid",
                        "read",
                        json!({"path":"skill://Guide/references/data.txt"}),
                    ),
                    (
                        "script",
                        "shell",
                        json!({"command":"sh .verona/skills/guide/scripts/check.sh"}),
                    ),
                ]),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let out = f
        .command(&server.uri())
        .args(["--permission-mode", "bypass", "Use both skills."])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.body_json().expect("request JSON"))
        .collect();
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "load_skill")
    );
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("Secret activation body")
    );
    let after = requests[1]["messages"].to_string();
    assert_eq!(
        after.matches("Secret activation body for guide.").count(),
        1
    );
    assert_eq!(
        after.matches("Secret activation body for extra.").count(),
        1
    );
    for id in ["first", "ordinary", "extra", "again"] {
        assert_ne!(tool_result(&requests[1], id)["is_error"], true);
    }
    assert_bundled_reads(&requests[2]);
    assert_eq!(
        std::fs::read_to_string(f.root.join("skill-effect")).unwrap(),
        "ran bundled check"
    );
    assert_activation_journal(&f);
}

/// `skill://` reads by the stored name and by a full-width spelling of it
/// both resolve; a name that breaks the naming rule is refused.
#[cfg(unix)]
fn assert_bundled_reads(request: &Value) {
    for id in ["file", "wide"] {
        assert!(
            tool_result(request, id)["content"]
                .to_string()
                .contains("Immutable observation from bundle."),
            "{id}"
        );
    }
    let invalid = tool_result(request, "invalid");
    assert_eq!(invalid["is_error"], true);
    assert!(
        invalid["content"]
            .to_string()
            .contains("invalid skill name: use lowercase letters, numbers or hyphens"),
        "{invalid}"
    );
}

#[cfg(unix)]
fn assert_activation_journal(f: &Fixture) {
    use std::sync::Arc;
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_model::{entry::EntryBody, id::Seq, transition::ContextTransition};
    use verona_store::{catalog::ModelIndexer, journal::Journal, layout::ProjectStore};
    let data = StorageLayout::under_home(f.root.join("home"))
        .project_data(&ProjectIdentity::resolve(&f.root).expect("fixture project"))
        .expect("project data");
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer)).expect("fixture store");
    let rows = store
        .read_events(
            &store.session_ids().expect("fixture sessions")[0],
            Seq::ZERO,
        )
        .expect("journal");
    let changes: Vec<_> = rows
        .iter()
        .filter(|r| r.kind.as_str() == "context.transition_committed")
        .map(|r| {
            serde_json::from_value::<ContextTransition>(r.data.clone()).expect("context transition")
        })
        .filter(|t| {
            t.entries
                .iter()
                .any(|e| matches!(e.body, EntryBody::Capability { .. }))
        })
        .collect();
    assert_eq!(changes.len(), 1);
    let entries = &changes[0].entries;
    assert_eq!(entries.len(), 5);
    assert!(
        entries[..3]
            .iter()
            .all(|e| matches!(e.body, EntryBody::Content { .. }))
    );
    assert!(
        entries[3..]
            .iter()
            .all(|e| matches!(e.body, EntryBody::Capability { .. }))
    );
}

#[tokio::test]
async fn a_resumed_session_can_activate_a_removed_manifest_from_its_epoch() {
    let f = fixture();
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let stream = match turn.fetch_add(1, Ordering::SeqCst) {
                1 => calls(&[("later", "load_skill", json!({"name":"guide"}))]),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let started = f
        .command(&server.uri())
        .args(["Begin.", "-o", "json"])
        .output()
        .await
        .unwrap();
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let result: Value = serde_json::from_slice(&started.stdout).unwrap();
    let id = result["session"].as_str().unwrap();
    std::fs::remove_file(f.root.join(".verona/skills/guide/SKILL.md")).unwrap();
    let resumed = f
        .subcommand(&server.uri(), "sessions")
        .args(["resume", id, "--prompt", "Use the guide.", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let req = server.received_requests().await.unwrap();
    let body: Value = req[2].body_json().unwrap();
    assert_ne!(tool_result(&body, "later")["is_error"], true);
    assert_eq!(
        body["messages"]
            .to_string()
            .matches("Secret activation body for guide.")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_competing_scope_finish_and_skill_load_use_the_first_context_action() {
    for load_first in [true, false] {
        let f = fixture();
        let commands = f.root.join(".verona/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("task.md"),"---\ndescription: Task\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nComplete.").unwrap();
        let server = MockServer::start().await;
        let turn = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let load = ("load", "load_skill", json!({"name":"guide"}));
                let finish = ("finish", "scope_finish", json!({"structured":true}));
                let stream = match turn.fetch_add(1, Ordering::SeqCst) {
                    0 if load_first => calls(&[load, finish]),
                    0 => calls(&[finish, load]),
                    1 if load_first => {
                        calls(&[("retry-finish", "scope_finish", json!({"structured":true}))])
                    }
                    _ => response(),
                };
                ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
            })
            .expect(if load_first { 3 } else { 2 })
            .mount(&server)
            .await;
        let out = f
            .command(&server.uri())
            .args([
                "--command",
                "task",
                "--command-grant",
                "scope_finish",
                "-o",
                "json",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["command_result"], true);
        let requests = server.received_requests().await.unwrap();
        let second: Value = requests[1].body_json().unwrap();
        assert_eq!(
            second["messages"]
                .to_string()
                .contains("Secret activation body for guide."),
            load_first
        );
        if load_first {
            assert_eq!(tool_result(&second, "finish")["is_error"], true);
        }
        let final_body: Value = requests.last().unwrap().body_json().unwrap();
        assert!(
            !final_body["messages"]
                .to_string()
                .contains("Secret activation body for guide.")
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_skill_cannot_grant_file_or_shell_permissions() {
    let f = fixture();
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"),"[[permissions.rules]]\neffect='deny'\ntool={name='read'}\nargs=[{path={anchor='workspace',glob='.verona/skills/guide/references/data.txt'}}]\n[[permissions.rules]]\neffect='deny'\ntool={name='shell'}\n").unwrap();
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let stream = match turn.fetch_add(1, Ordering::SeqCst) {
                0 => calls(&[("load", "load_skill", json!({"name":"guide"}))]),
                1 => calls(&[
                    (
                        "file",
                        "read",
                        json!({"path":"skill://guide/references/data.txt"}),
                    ),
                    (
                        "wide",
                        "read",
                        json!({"path":"skill://\u{ff47}\u{ff55}\u{ff49}\u{ff44}\u{ff45}/references/data.txt"}),
                    ),
                    (
                        "invalid",
                        "read",
                        json!({"path":"skill://Guide/references/data.txt"}),
                    ),
                    (
                        "script",
                        "shell",
                        json!({"command":"sh .verona/skills/guide/scripts/check.sh"}),
                    ),
                ]),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let out = f
        .command(&server.uri())
        .arg("Use guide.")
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let req = server.received_requests().await.unwrap();
    let body: Value = req[2].body_json().unwrap();
    for id in ["file", "script"] {
        assert_eq!(tool_result(&body, id)["is_error"], true);
    }
    assert!(
        !body["messages"]
            .to_string()
            .contains("Immutable observation from bundle.")
    );
    assert!(!f.root.join("skill-effect").exists());
}
