//! Only preapproved permissions on a live activation reach the shell (#249).

use super::{
    AtomicUsize, Fixture, Mock, MockServer, Ordering, ResponseTemplate, Value, calls, fixture,
    json, method, response, thinking_first, tool_result,
};
use std::{fs, path::PathBuf, process::Stdio, sync::Arc};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_model::{
    control::{Grant, GrantScope},
    id::Seq,
    refs::ActorRef,
};
use verona_store::{catalog::ModelIndexer, journal::Journal, layout::ProjectStore};

const REQUESTS: &str =
    "Bash(printf approved), Bash(printf denied) Bash(printf ask) Bash(printf extra)";
const CEILING: &str =
    "Bash(printf approved) Bash(printf denied) Bash(printf ask) Bash(printf missing)";
const TASK: &str = "---\ndescription: Task\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nComplete.";

fn manifest(f: &Fixture) -> PathBuf {
    f.root
        .canonicalize()
        .expect("canonicalize checkout")
        .join(".verona/skills/guide/SKILL.md")
}

fn grants(f: &Fixture, requested: &str, host: bool) -> PathBuf {
    let path = manifest(f);
    let source = format!(
        "---\nname: guide\ndescription: Guide.\nallowed-tools: '{requested}'\n---\nActive guide."
    );
    fs::write(&path, source).expect("write skill frontmatter");
    let dir = f.root.join(if host { "home/config" } else { ".verona" });
    fs::create_dir_all(&dir).expect("create settings directory");
    let config = dir.join("config.toml");
    fs::write(
        &config,
        format!(
            "[permissions]\ndeny = ['Bash(printf denied)']\nask = ['Bash(printf ask)']\n\
         [[permissions.skill_grants]]\nmanifest = {}\nallow = '{CEILING}'\n",
            json!(path)
        ),
    )
    .expect("write host rules");
    config
}

async fn trust(f: &Fixture, url: &str) {
    let out = f
        .subcommand(url, "trust")
        .arg("--yes")
        .output()
        .await
        .expect("run trust command");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn provider(turns: Vec<String>) -> MockServer {
    let server = MockServer::start().await;
    let count = u64::try_from(turns.len()).expect("turn count");
    let index = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let body = turns
                .get(index.fetch_add(1, Ordering::SeqCst))
                .cloned()
                .unwrap_or_else(response);
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(count)
        .mount(&server)
        .await;
    server
}

fn shell(id: &'static str) -> (&'static str, &'static str, Value) {
    (id, "shell", json!({"command":"printf approved"}))
}

fn load() -> (&'static str, &'static str, Value) {
    ("load", "load_skill", json!({"name":"guide"}))
}

fn grants_in(f: &Fixture) -> Vec<(Grant, bool)> {
    let data = StorageLayout::under_home(f.root.join("home"))
        .project_data(&ProjectIdentity::resolve(&f.root).expect("project identity"))
        .expect("project data");
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer)).expect("open project");
    let rows = store
        .read_events(&store.session_ids().expect("list sessions")[0], Seq::ZERO)
        .expect("read events");
    rows.iter()
        .filter(|r| r.kind.as_str() == "control.grant_given")
        .map(|r| serde_json::from_value::<Grant>(r.data.clone()).expect("decode grant"))
        .filter(|grant| grant.granted_by == ActorRef::Harness)
        .map(|grant| {
            let ended = rows.iter().any(|r| {
                r.kind.as_str() == "control.grant_revoked" && r.data["grant_id"] == json!(grant.id)
            });
            (grant, ended)
        })
        .collect()
}

/// `verona run`, `config validate` and `doctor` read the same tables (#1429).
#[tokio::test]
async fn each_command_rejects_ambiguous_or_unsupported_host_approvals() {
    let f = fixture();
    let config = grants(&f, REQUESTS, true);
    // A session ignores this table, so no command may blame it.
    let checkout = f.root.join(".verona/config.toml");
    fs::write(checkout, "permissions.skill_grants=[{manifest='x'}]").unwrap();
    // Only the accepted table lets a run reach the model.
    let server = provider(vec![response()]).await;
    let place = format!("{}:2:15 (user layer)", config.display());
    let paths = "expected unique absolute manifest paths without '..'";
    for (entry, error) in [
        (
            "manifest='/x/SKILL.md'\nallow='Bash(printf approved)'",
            None,
        ),
        (
            "manifest='SKILL.md'\nallow='Read'",
            Some("\"SKILL.md\" is not an absolute path"),
        ),
        ("manifest='/x/../SKILL.md'\nallow='Read'", Some(paths)),
        (
            "manifest='/x/SKILL.md'\nallow='Read Unknown(*)'",
            Some("invalid allow list: "),
        ),
        (
            "manifest='/x/SKILL.md'\nallow='Read'\n[[permissions.skill_grants]]\nmanifest='/x/SKILL.md'\nallow='Write'",
            Some(paths),
        ),
    ] {
        let text = format!("# Host settings\n[[permissions.skill_grants]]\n{entry}\n");
        fs::write(&config, text).unwrap();
        let error = error.map(|error| format!("{place}: key `permissions.skill_grants`: {error}"));
        let out = f
            .subcommand(&server.uri(), "config")
            .args(["validate", "--json"])
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.success(), error.is_none(), "{entry}: {out:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["valid"], error.is_none());
        if let Some(error) = &error {
            assert!(body["error"].as_str().unwrap().contains(error), "{body}");
        }

        let run = f
            .command(&server.uri())
            .arg("Go")
            .stdin(Stdio::null())
            .output()
            .await
            .unwrap();
        assert_eq!(run.status.success(), error.is_none(), "{entry}: {run:?}");
        if let Some(error) = &error {
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(stderr.contains(error), "{stderr}");
        }

        let doctor = f
            .subcommand(&server.uri(), "doctor")
            .arg("--json")
            .output()
            .await
            .unwrap();
        assert_eq!(
            doctor.status.code(),
            Some(i32::from(error.is_some())),
            "{entry}: {doctor:?}"
        );
        let body: Value = serde_json::from_slice(&doctor.stdout).unwrap();
        let failed: Vec<_> = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| check["status"] == "failed")
            .map(|check| (&check["name"], &check["message"]))
            .collect();
        let expected = error.map(|_| {
            let message = format!("Invalid value for permissions.skill_grants at {place}.");
            (json!("permissions.skill_grants"), json!(message))
        });
        assert_eq!(
            failed,
            expected.iter().map(|(n, m)| (n, m)).collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
async fn only_the_approved_intersection_is_callable_inside_the_skill_attempt() {
    let f = fixture();
    grants(&f, REQUESTS, true);
    let command = f.root.join(".verona/commands");
    fs::create_dir_all(&command).unwrap();
    fs::write(command.join("task.md"), TASK).unwrap();
    let server = provider(vec![
        calls(&[
            load(),
            ("repeat", "load_skill", json!({"name":"guide"})),
            shell("same-batch"),
        ]),
        calls(&[
            shell("inside"),
            ("denied", "shell", json!({"command":"printf denied"})),
            ("ask", "shell", json!({"command":"printf ask"})),
            ("extra", "shell", json!({"command":"printf extra"})),
            ("missing", "shell", json!({"command":"printf missing"})),
        ]),
        calls(&[("finish", "scope_finish", json!({"structured":true}))]),
        calls(&[shell("outside")]),
        response(),
    ])
    .await;
    trust(&f, &server.uri()).await;
    let out = f
        .command(&server.uri())
        .env("SHELL", "/bin/sh")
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
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["command_result"],
        true
    );
    let requests = server.received_requests().await.unwrap();
    let inside: Value = requests[2].body_json().unwrap();
    let grants = grants_in(&f);
    assert_eq!(
        grants.len(),
        1,
        "load result {:?}",
        tool_result(&inside, "load")
    );
    assert!(matches!(grants[0].0.scope, GrantScope::Attempt { .. }));
    assert!(grants[0].1);
    let approved = tool_result(&inside, "inside");
    assert_ne!(approved["is_error"], true, "{approved}");
    assert!(approved["content"].to_string().contains("approved"));
    for id in ["same-batch", "denied", "ask", "extra", "missing"] {
        assert_eq!(tool_result(&inside, id)["is_error"], true, "{id}");
    }
    let after: Value = requests[4].body_json().unwrap();
    assert_eq!(tool_result(&after, "outside")["is_error"], true);
    assert!(!after["messages"].to_string().contains("Active guide."));
}

#[tokio::test]
async fn a_restart_uses_the_frozen_manifest_but_rechecks_the_host_ceiling() {
    let f = fixture();
    let config = grants(&f, REQUESTS, true);
    let server = provider(vec![
        response(),
        calls(&[load()]),
        calls(&[shell("resumed")]),
        response(),
        calls(&[shell("removed")]),
        response(),
    ])
    .await;
    trust(&f, &server.uri()).await;
    let started = f.run(&server.uri(), "json").await;
    assert!(started.status.success());
    fs::remove_file(manifest(&f)).unwrap();
    for round in 0..2 {
        if round == 1 {
            fs::write(&config, "").unwrap();
        }
        let out = f
            .subcommand(&server.uri(), "sessions")
            .env("SHELL", "/bin/sh")
            .args(["resume", "--latest", "--prompt", "Continue.", "--json"])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let requests = server.received_requests().await.unwrap();
    let first: Value = requests[3].body_json().unwrap();
    let grants = grants_in(&f);
    assert_eq!(
        grants.len(),
        1,
        "load result {:?}",
        tool_result(&first, "load")
    );
    assert_eq!(grants[0].0.scope, GrantScope::Session);
    assert_ne!(tool_result(&first, "resumed")["is_error"], true);
    let next: Value = requests[5].body_json().unwrap();
    assert_eq!(tool_result(&next, "removed")["is_error"], true);
}

#[tokio::test]
async fn checkout_rules_invalid_requests_and_untrusted_activations_never_mint_grants() {
    for (trusted, host, requested) in [
        (false, true, REQUESTS),
        (true, false, REQUESTS),
        (true, true, "Bash(printf approved) Unsupported(*)"),
        (true, true, "Bash(printf *)"),
    ] {
        let f = fixture();
        grants(&f, requested, host);
        let server = provider(vec![calls(&[load()]), calls(&[shell("run")]), response()]).await;
        if trusted {
            trust(&f, &server.uri()).await;
        }
        let out = f
            .command(&server.uri())
            .env("SHELL", "/bin/sh")
            .args(["Use guide.", "-o", "json"])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let requests = server.received_requests().await.unwrap();
        let body: Value = requests[2].body_json().unwrap();
        assert_ne!(tool_result(&body, "load")["is_error"], true);
        assert_eq!(tool_result(&body, "run")["is_error"], true, "{requested}");
        assert_eq!(grants_in(&f), []);
    }
}

/// Withdrawing hosted search copies the conversation into a new epoch
/// (#1204). A grant belongs to one activation, and a copy is not it.
#[tokio::test]
async fn a_new_epoch_keeps_the_manual_and_ends_its_grant() {
    let f = fixture();
    let config = grants(&f, REQUESTS, true);
    let rules = fs::read_to_string(&config).unwrap();
    let search = "[web_search]\nhosted=true\n";
    fs::write(&config, format!("{rules}{search}")).unwrap();
    let server = provider(vec![
        thinking_first(&calls(&[load()]), "fixture"),
        thinking_first(&calls(&[shell("before")]), "fixture"),
        response(),
        calls(&[("reload", "load_skill", json!({"name":"guide"}))]),
        calls(&[shell("after")]),
        response(),
    ])
    .await;
    trust(&f, &server.uri()).await;
    let started = f
        .command(&server.uri())
        .env("SHELL", "/bin/sh")
        .args(["Use guide.", "-o", "json"])
        .output()
        .await
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    let ask = "[[permissions.rules]]\neffect='ask'\ntool={name='web_search'}\n";
    fs::write(&config, format!("{rules}{search}{ask}")).unwrap();
    let resumed = f
        .subcommand(&server.uri(), "sessions")
        .env("SHELL", "/bin/sh")
        .args(["resume", "--latest", "--prompt", "Continue.", "--json"])
        .output()
        .await
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let requests: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect();
    let replayed = |body: &Value| body["messages"].to_string().matches("\"thinking\"").count();
    assert!(replayed(&requests[2]) > 0);
    assert_ne!(tool_result(&requests[2], "before")["is_error"], true);
    assert_eq!(replayed(&requests[3]), 0);
    assert!(
        requests[3]["messages"]
            .to_string()
            .contains("Active guide.")
    );
    // The manual is still active, so loading it again grants nothing either.
    assert_ne!(tool_result(&requests[4], "reload")["is_error"], true);
    assert_eq!(tool_result(&requests[5], "after")["is_error"], true);
    assert_eq!(grants_in(&f).len(), 1);
}
