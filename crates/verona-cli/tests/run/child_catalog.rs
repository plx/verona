//! A new child of a resumed session looks its model up in the current catalog,
//! and the session itself keeps the one it recorded (#1266).

use super::catalog_resume::resume_and_send;
use super::{Fixture, Mock, MockServer, ResponseTemplate, method, response};
use crate::{project_store, response_with, saved_catalog};
use serde_json::{Value, json};
use std::sync::Arc;
use verona_catalog::{
    model::{Catalog, Model},
    snapshot::{SNAPSHOT_CHANGED, from_models_dev_value},
};
use verona_core::session::{Session, SessionEnv};
use verona_store::layout::ProjectStore;
use verona_store::objects::{FsObjectStore, ObjectStore};

/// The model of the parent, which only the older catalog has.
const PARENT: &str = "claude-opus-5-5";
/// The current default for a child, which only the current catalog has.
const CHILD: &str = "claude-sonnet-5-6";
/// The model that `sonnet` names in the older catalog.
const OLD_ALIAS: &str = "claude-sonnet-5-5";

/// Ends each turn at once, except that a parent told to delegate starts a
/// child with the arguments `spawn` and waits for its result.
pub(super) async fn provider(spawn: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().expect("JSON request");
            let messages = body["messages"].as_array().expect("messages");
            let results: Vec<_> = messages
                .iter()
                .filter_map(|message| message["content"].as_array())
                .flatten()
                .filter(|block| block["type"] == "tool_result")
                .collect();
            let call = |tool: &str, arguments: &Value| {
                response_with(
                    &json!({"type":"tool_use","id":tool,"name":tool,"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":arguments.to_string()}),
                    "tool_use",
                )
            };
            let delegates =
                body["model"] == PARENT && body["messages"].to_string().contains("Delegate");
            let reply = match results[..] {
                [] if delegates => call("child_spawn", &spawn),
                [started] if delegates => {
                    let text = started["content"].to_string().replace('\\', "");
                    let (_, id) = text.split_once(r#""task_id":""#).expect("task id");
                    let (id, _) = id.split_once('"').expect("end of the task id");
                    call("child_wait", &json!({"task_id":id}))
                }
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

/// The bundled feed without `missing`, with the alias `sonnet` on `alias`.
fn feed(missing: &str, alias: &str) -> Value {
    let mut feed = saved_catalog::feed_without("anthropic", missing);
    feed["anthropic"]["models"][alias]["aliases"] = json!(["sonnet"]);
    feed
}

/// The catalog that `session` recorded.
pub(super) fn recorded(fixture: &Fixture, session: &str) -> Catalog {
    let store = Arc::new(project_store(fixture));
    let env = SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    );
    let session = Session::open(env, session.parse().expect("session id")).expect("open session");
    let reference = session.settings().expect("settings").catalog_ref();
    let digest = reference.expect("a recorded catalog");
    let object = store.objects().get(digest.as_digest()).expect("catalog");
    Catalog::thaw(&object.bytes).expect("thaw")
}

/// Sends `prompt` to a session with `verona serve` or `verona sessions resume`.
async fn resume(fixture: &Fixture, url: &str, serve: bool, session: &str, prompt: &str) {
    if serve {
        let content = json!([{"kind":"text","text":prompt}]);
        resume_and_send(
            fixture,
            fixture.subcommand(url, "serve"),
            session,
            content,
            1,
        )
        .await;
        return;
    }
    let output = fixture
        .subcommand(url, "sessions")
        .args(["resume", session, "--prompt", prompt, "--json"])
        .output()
        .await
        .expect("resume the session");
    assert!(output.status.success(), "{output:?}");
}

/// The catalog that the parent records, which has the parent's model.
fn older() -> Value {
    feed(CHILD, OLD_ALIAS)
}

/// The catalog in use once the parent is resumed.
fn current() -> Value {
    feed(PARENT, CHILD)
}

struct Delegated {
    fixture: Fixture,
    server: MockServer,
    /// The session that was resumed and then started `child`.
    parent: String,
    child: String,
}

/// Starts a session on [`PARENT`] with the arguments `start`. Then replaces
/// the catalog and the default models, as an upgrade does, resumes the session
/// and has it start a child with the arguments `spawn`.
async fn delegate(serve: bool, start: &[&str], spawn: Value) -> Delegated {
    let fixture = Fixture::new();
    let home = fixture.root.join("home");
    let config = home.join("config");
    std::fs::create_dir_all(&config).expect("create config");
    let configure = |main: &str, child: &str| {
        let text = format!(
            "[permissions]\ndefault_mode = 'bypass'\n\
             [providers.anthropic.roles]\nmain.model = '{main}'\nchild.model = '{child}'\n"
        );
        std::fs::write(config.join("config.toml"), text).expect("write config");
    };
    let agents = fixture.root.join(".claude/agents");
    std::fs::create_dir_all(&agents).expect("create agents");
    std::fs::write(
        agents.join("reader.md"),
        "---\nname: reader\ndescription: Read the greeting\nmodel: sonnet\n---\nRead it.",
    )
    .expect("write agent");
    let server = provider(spawn).await;
    let url = server.uri();

    configure(PARENT, OLD_ALIAS);
    saved_catalog::save(&home, &older().to_string(), SNAPSHOT_CHANGED);
    let run = fixture
        .command(&url)
        .args(["Read the greeting.", "-o", "json"])
        .args(start)
        .output()
        .await
        .expect("start verona");
    assert!(run.status.success(), "{run:?}");
    let run: Value = serde_json::from_slice(&run.stdout).expect("JSON result");
    let parent = run["session"].as_str().expect("session id").to_owned();

    configure("claude-opus-5-6", CHILD);
    saved_catalog::save(&home, &current().to_string(), SNAPSHOT_CHANGED);
    resume(&fixture, &url, serve, &parent, "Delegate it.").await;
    let events = crate::session_events(&fixture, &parent);
    let mut children = events
        .iter()
        .filter_map(|event| event.data["child_session_id"].as_str());
    let child = children.next().expect("a child session").to_owned();
    assert_eq!(children.next(), None);
    Delegated {
        fixture,
        server,
        parent,
        child,
    }
}

/// The models of `catalog`, without the date that only a bundled one has.
fn models(catalog: &Catalog) -> Vec<Model> {
    catalog.models().cloned().collect()
}

/// Checks that a child started with `spawn` runs on [`CHILD`], and that it
/// and its parent each keep the catalog that they started with.
async fn check(serve: bool, spawn: Value) {
    let Delegated {
        fixture,
        server,
        parent,
        child,
    } = delegate(serve, &[], spawn.clone()).await;
    for (name, session, feed) in [("parent", &parent, older()), ("child", &child, current())] {
        let feed = from_models_dev_value(feed, None).expect("catalog");
        assert!(
            models(&recorded(&fixture, session)) == models(&feed),
            "serve: {serve}, the {name} recorded another catalog"
        );
    }

    // The older catalog is current again, and it lacks the child's model.
    let home = fixture.root.join("home");
    saved_catalog::save(&home, &older().to_string(), SNAPSHOT_CHANGED);
    resume(&fixture, &server.uri(), serve, &child, "Read it again.").await;
    let requests = server.received_requests().await.expect("requests");
    let mut models: Vec<_> = requests
        .iter()
        .map(|request| {
            let body: Value = request.body_json().expect("JSON request");
            body["model"].as_str().expect("model").to_owned()
        })
        .collect();
    // The parent can wait before or after the first request of the child.
    models.sort();
    assert_eq!(
        models,
        [PARENT, PARENT, PARENT, PARENT, CHILD, CHILD],
        "serve: {serve}, child: {spawn}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_child_of_a_resumed_session_runs_on_a_model_that_only_the_current_catalog_has() {
    for serve in [false, true] {
        check(serve, json!({"task":"Read the greeting."})).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_a_resumed_session_starts_runs_on_the_model_its_alias_names_now() {
    for serve in [false, true] {
        check(serve, json!({"task":"Read the greeting.","agent":"reader"})).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_fails_on_a_model_from_its_parent_that_the_current_catalog_lacks() {
    for serve in [false, true] {
        let spawn = json!({"task":"Read the greeting.","role":"main"});
        let run = delegate(serve, &["--model", PARENT], spawn).await;
        let requests = run.server.received_requests().await.expect("requests");
        // The parent runs on its model all the same. The child sends nothing.
        assert_eq!(requests.len(), 4, "serve: {serve}");
        let last: Value = requests[3].body_json().expect("JSON request");
        let reason = format!(
            "session override for role `main` on anthropic cannot serve it: \
             {PARENT} is not in the catalog, so requirements cannot be checked"
        );
        let messages = last["messages"].to_string();
        assert!(messages.contains(&reason), "serve: {serve}, {messages}");
    }
}
