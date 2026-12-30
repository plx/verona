//! The user's `models.json` changes the model catalog of every command and
//! every new session (#1391, #1490).

use super::{Fixture, Mock, MockServer, ResponseTemplate, child_catalog, method, response};
use crate::{project_store, saved_catalog, session_events};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Output};
use verona_catalog::snapshot::{SNAPSHOT_CHANGED, SNAPSHOT_DATE};
use verona_model::{
    event::RawEvent,
    id::{ObjectRef, Seq, SessionId},
};
use verona_store::{journal::Journal, objects::ObjectStore};
use verona_types::MediaType;

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-6";
const ZERO: &str = "[providers.anthropic.data_policy]\nretention = 'zero'\n";

struct Project {
    fixture: Fixture,
    server: MockServer,
}

impl Project {
    async fn new() -> Self {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|request: &wiremock::Request| {
                // Usage is priced by the model that the reply names.
                let body: Value = request.body_json().expect("JSON");
                let model = body["model"].as_str().expect("a model");
                let reply = response().replace("claude-opus-5-6", model);
                ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
            })
            .mount(&server)
            .await;
        Self::with(server)
    }

    /// A project whose provider is `server`.
    fn with(server: MockServer) -> Self {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.root.join("home/config")).expect("configuration directory");
        Self { fixture, server }
    }

    fn file(&self) -> PathBuf {
        self.fixture.root.join("home/config/models.json")
    }

    /// Writes `models` as the user's changes to the models of Anthropic.
    fn change(&self, models: &Value) {
        let text = json!({"anthropic": {"models": models}}).to_string();
        fs::write(self.file(), text).expect("write the overrides");
    }

    fn configure(&self, text: &str) {
        fs::write(self.fixture.root.join("home/config/config.toml"), text).expect("configure");
    }

    async fn verona(&self, args: &[&str]) -> Output {
        let mut command = self.fixture.subcommand(&self.server.uri(), args[0]);
        command.args(&args[1..]).output().await.expect("run verona")
    }

    /// The JSON answer of a command that succeeds.
    async fn json(&self, args: &[&str]) -> Value {
        let output = self.verona(args).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).expect("a JSON answer")
    }

    /// The error of a command that fails.
    async fn error(&self, args: &[&str]) -> String {
        let output = self.verona(args).await;
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        String::from_utf8(output.stderr).expect("UTF-8")
    }

    /// Records a session that ran with `args`.
    async fn run(&self, args: &[&str]) -> String {
        let run = [&["run", "Hello.", "-o", "json"], args].concat();
        let session = &self.json(&run).await["session"];
        session.as_str().expect("a session").to_owned()
    }

    async fn cost(&self, session: &str) -> Value {
        let mut report = self.json(&["usage", "--json", "--session", session]).await;
        report["total"]["cost_usd"].take()
    }

    /// The checks of `verona doctor` with this name.
    async fn checks(&self, name: &str) -> Vec<Value> {
        let output = self.verona(&["doctor", "--json"]).await;
        let mut report: Value = serde_json::from_slice(&output.stdout).expect("a JSON report");
        let mut checks = report["checks"].take();
        let checks = checks.as_array_mut().expect("checks");
        checks.retain(|check| check["name"] == name);
        std::mem::take(checks)
    }

    /// The model of each request so far.
    async fn sent(&self) -> Vec<String> {
        let requests = self.server.received_requests().await.expect("requests");
        let body = |request: &wiremock::Request| request.body_json::<Value>().expect("JSON");
        let model = |body: Value| body["model"].as_str().expect("a model").to_owned();
        requests.iter().map(body).map(model).collect()
    }
}

/// The entry of a model in `verona models list --json`.
fn listed<'a>(list: &'a Value, provider: &str, id: &str) -> Option<&'a Value> {
    let mut models = list["models"].as_array().into_iter().flatten();
    models.find(|model| model["provider"] == provider && model["id"] == id)
}

#[tokio::test]
async fn every_command_and_a_new_session_see_the_same_changes() {
    let project = Project::new().await;
    project.configure(
        "[chat_completions.lab]\nbase_url = 'http://localhost/v1'\nauth = 'none'\n\
         [chat_completions.lab.models.demo]\ncontext_window = 8000\noutput_limit = 4000\n",
    );
    let text = json!({
        "anthropic": {"models": {
            (OPUS): {
                "aliases": ["mine"],
                "limit": {"output": 64000},
                "cost": {"input": 1_000_000, "output": 0},
                "limits": {"context": 5}
            },
            "claude-opus-4-5": null
        }},
        "lab": {"models": {
            "demo": {"cost": {"input": 1, "output": 2}, "tool_call": true},
            "large": {"limit": {"context": 32000, "output": 4000}}
        }}
    });
    fs::write(project.file(), text.to_string()).expect("write the overrides");
    let file = project.file().display().to_string();

    let list = project.json(&["models", "list", "--json"]).await;
    let in_use = json!({"source": "bundled", "passed_over": null, "overrides": {
        "file": file,
        "changes": [
            {"provider": "anthropic", "model": "claude-opus-4-5", "change": "removed"},
            {"provider": "anthropic", "model": OPUS, "change": "changed", "fields": [
                "aliases", "output_limit", "pricing.input", "pricing.output"
            ]},
            {"provider": "lab", "model": "demo", "change": "changed",
                "fields": ["features.tools", "pricing"]},
            {"provider": "lab", "model": "large", "change": "added"},
        ],
        "unused": [format!("anthropic.models.{OPUS}.limits")],
    }});
    let opus = listed(&list, "anthropic", OPUS).expect("in the list");
    assert_eq!(opus["output_limit"], 64000);
    assert_eq!(opus["context_window"], 1_000_000);
    assert_eq!(opus["aliases"], json!(["mine"]));
    assert_eq!(
        listed(&list, "lab", "demo").expect("listed")["context_window"],
        8000
    );
    assert!(listed(&list, "lab", "large").is_some());
    assert_eq!(listed(&list, "anthropic", "claude-opus-4-5"), None);
    assert_eq!(list["catalog"], in_use);

    for view in [
        &["models", "roles", "--json"][..],
        &["models", "resolve", "main", "--json"],
    ] {
        assert_eq!(project.json(view).await["catalog"], in_use, "{view:?}");
    }
    let note = format!("the bundled model catalog of {SNAPSHOT_DATE} with the overrides in {file}");
    let shown = project.verona(&["models", "list"]).await;
    let shown = String::from_utf8(shown.stderr).expect("UTF-8");
    assert_eq!(shown, format!("verona models: using {note}\n"));

    let unused = format!(
        "Entries in {file} have no effect, because the catalog lacks the model or Verona does \
         not read the key: anthropic.models.{OPUS}.limits."
    );
    let valid = project.json(&["config", "validate", "--json"]).await;
    assert_eq!(valid, json!({"valid": true, "warnings": [unused]}));
    let [check] = &project.checks("catalog").await[..] else {
        panic!("one check for the catalog");
    };
    assert_eq!(check["status"], "ok");
    assert_eq!(check["message"], format!("Using {note}."));
    let [changes, nothing] = &project.checks("catalog.overrides").await[..] else {
        panic!("one check for the changes and one for the entry without effect");
    };
    assert_eq!(changes["status"], "ok");
    let changes = changes["message"].as_str().expect("a message");
    for part in [
        &format!("{file} removes anthropic/claude-opus-4-5, changes anthropic/{OPUS} (aliases, "),
        "changes lab/demo (features.tools, pricing), adds lab/large.",
    ] {
        assert!(changes.contains(part), "{changes}");
    }
    assert_eq!(
        [&nothing["status"], &nothing["message"]],
        ["warning", &*unused]
    );

    // The new session records what the list shows, and sends the model's id.
    for model in ["mine", OPUS] {
        let session = project.run(&["--model", model]).await;
        let recorded = child_catalog::recorded(&project.fixture, &session);
        let models: Vec<_> = recorded.models().collect();
        assert_eq!(json!(models), list["models"]);
        assert_eq!(project.cost(&session).await, 8.0, "{model}");
    }
    assert_eq!(project.sent().await, [OPUS, OPUS]);
}

#[tokio::test]
async fn a_role_preference_and_an_agent_file_can_name_a_model_by_the_users_alias() {
    let project = Project::new().await;
    project.change(&json!({OPUS: {"aliases": ["mine", "sonnet"]}}));
    project.configure("providers.anthropic.roles.main = {model = 'mine', effort = 'low'}\n");
    let main = project.json(&["models", "resolve", "main", "--json"]).await;
    assert_eq!([&main["model"], &main["settings"]["effort"]], [OPUS, "low"]);
    // The preference tunes the model under its id too.
    project.run(&["--model", OPUS]).await;
    let requests = project.server.received_requests().await.expect("requests");
    let body: Value = requests[0].body_json().expect("JSON");
    assert_eq!(
        [&body["model"], &body["output_config"]["effort"]],
        [OPUS, "low"]
    );

    let agents = project.fixture.root.join(".claude/agents");
    fs::create_dir_all(&agents).expect("agent directory");
    for (name, model) in [("known", "mine"), ("unknown", "nobody")] {
        let text = format!("---\nname: {name}\ndescription: Test.\nmodel: {model}\n---\nWork.");
        fs::write(agents.join(format!("{name}.md")), text).expect("write an agent file");
    }
    let skipped = project.checks("layouts.agent").await;
    let skipped: Vec<_> = skipped
        .iter()
        .map(|check| check["message"].to_string())
        .collect();
    assert!(
        matches!(&skipped[..], [only] if only.contains("unknown.md")),
        "{skipped:?}"
    );
}

#[tokio::test]
async fn a_refresh_leaves_the_file_alone_and_does_not_undo_it() {
    let project = Project::new().await;
    // The second entry has nothing to change until the refresh brings its model.
    project
        .change(&json!({OPUS: {"limit": {"output": 64000}}, "claude-new-9": {"aliases": ["n"]}}));
    let before = fs::read(project.file()).expect("read the overrides");
    let list = project.json(&["models", "list", "--json"]).await;
    let unused = &list["catalog"]["overrides"]["unused"];
    assert_eq!(unused, &json!(["anthropic.models.claude-new-9"]));

    let mut feed = saved_catalog::feed_without("anthropic", "claude-opus-4-5");
    feed["anthropic"]["models"][OPUS]["limit"] = json!({"context": 900_000, "output": 90_000});
    feed["anthropic"]["models"]["claude-new-9"] = json!({"limit": {"context": 9, "output": 9}});
    super::catalog_resume::refresh(
        project.fixture.subcommand(&project.server.uri(), "models"),
        &MockServer::start().await,
        feed,
    )
    .await;
    let list = project.json(&["models", "list", "--json"]).await;
    assert_eq!(list["catalog"]["source"], "cached");
    assert_eq!(list["catalog"]["overrides"]["unused"], json!([]));
    let opus = listed(&list, "anthropic", OPUS).expect("listed");
    assert_eq!(
        [&opus["context_window"], &opus["output_limit"]],
        [900_000, 64_000]
    );
    let new = listed(&list, "anthropic", "claude-new-9").expect("listed");
    assert_eq!(new["aliases"], json!(["n"]));
    assert_eq!(
        fs::read(project.file()).expect("read the overrides"),
        before
    );
}

#[tokio::test]
async fn a_resumed_session_keeps_the_catalog_that_it_recorded() {
    let project = Project::new().await;
    let priced = |model: &str, input: u32| json!({(model): {"aliases": ["mine"], "cost": {"input": input, "output": 0}}});
    project.change(&priced(OPUS, 1_000_000));
    let old = project.run(&["--model", "mine"]).await;
    assert_eq!(project.cost(&old).await, 8.0);
    // The pin has the ID. A child that a later process starts inherits the pin
    // and looks it up in the catalog of that time, where another model has the
    // alias.
    let inspect = ["inspect", "settings", "--session", &old, "--json"];
    let pins = &project.json(&inspect).await["model_overrides"];
    assert_eq!(pins["main"]["model"], OPUS);

    project.change(&priced(SONNET, 2_000_000));
    let new = project.run(&["--model", "mine"]).await;
    let resume = ["sessions", "resume", &old, "--prompt", "Again.", "--json"];
    project.json(&resume).await;
    assert_eq!(project.sent().await, [OPUS, SONNET, OPUS]);
    assert_eq!(
        [project.cost(&old).await, project.cost(&new).await],
        [16.0, 16.0]
    );

    // Both sessions have a catalog, so a report on them does not need the file.
    fs::write(project.file(), "{").expect("break the overrides");
    assert_eq!(project.cost(&old).await, 16.0);
}

/// A client of the server has no `--model`. It names the model in a control.
#[tokio::test]
async fn a_child_of_a_resumed_session_runs_on_the_model_that_a_client_chose_by_alias() {
    for at_start in [true, false] {
        // The parent starts a child in its own role, once it is told to delegate.
        let spawn = json!({"task": "Read the greeting.", "role": "main"});
        let project = Project::with(child_catalog::provider(spawn).await);
        project.configure(
            "permissions.default_mode = 'bypass'\n\
             providers.anthropic.roles.main.model = 'claude-haiku-4-5'\n",
        );
        project.change(&json!({OPUS: {"aliases": ["mine"]}}));

        let mut serve = project.fixture.subcommand(&project.server.uri(), "serve");
        let (child, mut client) = super::start_client(&mut serve);
        client.initialize().await;
        let choice = json!({
            "kind": "model_override", "role": "main", "provider": "anthropic", "model": "mine"
        });
        let controls = if at_start { vec![&choice] } else { vec![] };
        let start = json!({"command_id": "start", "controls": controls});
        client.send(2, "session/start_session", start).await;
        let session = client.until(|reply| reply["id"] == 2).await["result"]["session"].clone();
        let subscribe = json!({"session": session});
        client.send(3, "session/subscribe", subscribe).await;
        if !at_start {
            let choose = json!({"command_id": "choose", "session": session, "control": choice});
            client.send(4, "session/set_control", choose).await;
        }
        // The client sees the model's ID, and its own command.
        let changed = client
            .until(|frame| frame["params"]["event"]["type"] == "control_changed")
            .await;
        let command = if at_start { "start" } else { "choose" };
        assert_eq!(changed["params"]["command"], command, "{changed}");
        let shown = &changed["params"]["event"]["control"];
        assert_eq!(shown["model"], OPUS, "{changed}");
        drop(client);
        let stopped = child.wait_with_output().await.expect("stop the server");
        assert!(stopped.status.success(), "{stopped:?}");

        project.change(&json!({SONNET: {"aliases": ["mine"]}}));
        let session = session.as_str().expect("a session");
        let resume = [
            "sessions",
            "resume",
            session,
            "--prompt",
            "Delegate it.",
            "--json",
        ];
        project.json(&resume).await;
        // Three requests are the parent's, and one is the child's.
        assert_eq!(project.sent().await, [OPUS; 4], "at the start: {at_start}");
    }
}

/// Rewrites `session` as one from before sessions recorded their catalog.
fn forget_catalog(project: &Project, session: &str) {
    let mut rows = session_events(&project.fixture, session);
    let store = project_store(&project.fixture);
    let mut forgotten = 0;
    for row in &mut rows {
        let Some(Value::String(reference)) = row.data.get_mut("values_ref") else {
            continue;
        };
        let digest: ObjectRef = reference.parse().expect("an object reference");
        let object = store
            .objects()
            .get(digest.as_digest())
            .expect("the settings");
        let mut settings: Value = serde_json::from_slice(&object.bytes).expect("JSON settings");
        let fields = settings.as_object_mut().expect("an object");
        if fields.remove("catalog_ref").is_some() {
            let bytes = settings.to_string().into_bytes();
            store
                .objects()
                .put(&MediaType::JSON, &bytes)
                .expect("store the settings");
            *reference = ObjectRef::of(&bytes).to_string();
            forgotten += 1;
        }
    }
    assert_eq!(forgotten, 1, "the session recorded one catalog");
    drop(store);
    replace_journal(project, session, &rows);
}

/// Makes `rows` all that `session` recorded.
fn replace_journal(project: &Project, session: &str, rows: &[RawEvent]) {
    let id: SessionId = session.parse().expect("a session ID");
    let journal = project_store(&project.fixture).session_path(&id);
    fs::remove_file(journal).expect("remove the journal");
    project_store(&project.fixture)
        .append_events(&id, Seq::ZERO, rows)
        .expect("write the journal");
}

#[tokio::test]
async fn usage_prices_a_session_without_a_catalog_from_the_one_in_use() {
    let project = Project::new().await;
    let session = project.run(&["--model", OPUS]).await;
    let recorded = project.cost(&session).await;
    project.change(&json!({OPUS: {"cost": {"input": 1_000_000, "output": 0}}}));
    assert_eq!(project.cost(&session).await, recorded);

    forget_catalog(&project, &session);
    assert_eq!(project.cost(&session).await, 8.0);
    fs::write(project.file(), "{").expect("break the overrides");
    let error = project.error(&["usage"]).await;
    let named = format!("verona usage: reading {}: ", project.file().display());
    assert!(error.starts_with(&named), "{error}");

    // A session that was stopped before its settings has nothing to price.
    let created = &session_events(&project.fixture, &session)[..1];
    replace_journal(&project, &session, created);
    let report = project.json(&["usage", "--json"]).await;
    assert_eq!(report["total"]["invocations"], 0);
    assert!(report.to_string().contains(&session), "{report}");
}

/// Checks that each command which needs the catalog, a session included, fails
/// with the name of the file and `reason`. `old` is a recorded session.
async fn refused(project: &Project, old: &str, reason: &str) {
    let named = format!(
        "reading {}: cannot use the model catalog overrides",
        project.file().display()
    );
    let names_both = |error: &str| {
        assert!(
            error.starts_with(&named) && error.contains(reason),
            "{error}"
        );
    };
    for args in [
        &["run", "Hello."][..],
        &["sessions", "resume", old, "--prompt", "Again."],
        &["models", "list"],
        &["models", "resolve", "main"],
        &["config", "validate"],
    ] {
        let error = project.error(args).await;
        let command = format!("verona {}: ", args[0]);
        names_both(error.strip_prefix(&command).expect("one error"));
    }
    for args in [["models", "list", "--json"], ["models", "roles", "--json"]] {
        let output = project.verona(&args).await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).expect("a JSON answer");
        names_both(report["error"].as_str().expect("an error"));
    }
    let checks = project.checks("catalog").await;
    let [check] = &checks[..] else {
        panic!("one check for the catalog: {checks:?}");
    };
    assert_eq!(check["status"], "failed");
    names_both(check["message"].as_str().expect("a message"));

    // A client of the server gets the reason and no path.
    let mut serve = project.fixture.subcommand(&project.server.uri(), "serve");
    let (child, mut client) = super::start_client(&mut serve);
    client.initialize().await;
    let start = json!({"command_id": "start"});
    client.send(2, "session/start_session", start).await;
    let reply = client.reply(2).await;
    let error = &reply["error"]["data"]["error"]["message"];
    let error = error.as_str().unwrap_or_else(|| panic!("{reply}"));
    let start = "cannot use the model catalog overrides in the user's models.json: ";
    assert!(
        error.starts_with(start) && error.contains(reason),
        "{error}"
    );
    let root = project.fixture.root.to_str().expect("UTF-8");
    assert!(!error.contains(root), "{error}");
    drop(client);
    let stopped = child.wait_with_output().await.expect("stop the server");
    assert!(stopped.status.success(), "{stopped:?}");
}

#[tokio::test]
async fn a_file_that_does_not_fit_stops_a_session_and_is_named() {
    let project = Project::new().await;
    let old = project.run(&[]).await;
    for (text, reason) in [
        ("{", "catalog JSON is invalid: EOF while parsing"),
        ("[]", "catalog overrides must be an object of providers"),
    ] {
        fs::write(project.file(), text).expect("write the overrides");
        refused(&project, &old, reason).await;
    }
    for (entry, reason) in [
        (
            json!({"limit": {"output": -1}}),
            format!("model anthropic/{OPUS} is invalid: invalid value"),
        ),
        (
            json!({"limit": {"output": 0}}),
            format!("the token limits of model anthropic/{OPUS} are not usable"),
        ),
        (
            json!({"cost": {"input": -1}}),
            format!("model anthropic/{OPUS} is invalid: expected a finite, non-negative"),
        ),
        (
            json!({"aliases": [SONNET]}),
            format!("alias {SONNET} of anthropic/{OPUS} is already taken"),
        ),
        (
            json!({"id": "other"}),
            format!("the entry {OPUS} has another `id`"),
        ),
    ] {
        project.change(&json!({OPUS: entry}));
        refused(&project, &old, &reason).await;
    }
    assert_eq!(
        project.sent().await.len(),
        1,
        "only the first run made a request"
    );
}

#[tokio::test]
async fn a_file_that_cannot_be_read_stops_a_session_and_a_link_is_followed() {
    const UNREADABLE: &str = "the override file cannot be read: ";
    let project = Project::new().await;
    let old = project.run(&[]).await;
    let file = project.file();
    fs::create_dir(&file).expect("obstruct the file");
    refused(&project, &old, UNREADABLE).await;
    fs::remove_dir(&file).expect("remove the directory");
    #[cfg(unix)]
    {
        let target = project.fixture.root.join("elsewhere.json");
        std::os::unix::fs::symlink(&target, &file).expect("create the link");
        refused(&project, &old, UNREADABLE).await;
        let text = json!({"anthropic": {"models": {OPUS: {"aliases": ["mine"]}}}});
        fs::write(target, text.to_string()).expect("write the target");
        project.run(&["--model", "mine"]).await;
        assert_eq!(project.sent().await[1..], [OPUS]);
    }
}

#[tokio::test]
async fn a_checkout_can_neither_supply_nor_name_the_file() {
    let project = Project::new().await;
    let text = json!({"anthropic": {"models": {OPUS: {"aliases": ["mine"]}}}}).to_string();
    let elsewhere = project.fixture.root.join("models.json");
    for directory in [".", ".verona", ".verona/config", "config"] {
        let directory = project.fixture.root.join(directory);
        fs::create_dir_all(&directory).expect("create a directory");
        fs::write(directory.join("models.json"), &text).expect("write a file");
    }
    let named = json!(elsewhere);
    let settings = format!("models = {named}\ncatalog = {named}\nmodel_overrides = {named}\n");
    for name in ["config.toml", "config.local.toml"] {
        fs::write(project.fixture.root.join(".verona").join(name), &settings).expect("configure");
    }
    let trusted = project.verona(&["trust", "--yes"]).await;
    assert!(trusted.status.success(), "{trusted:?}");
    let list = project.json(&["models", "list", "--json"]).await;
    let bundled = json!({"source": "bundled", "passed_over": null, "overrides": null});
    assert_eq!(list["catalog"], bundled);
    let error = project.error(&["run", "Hello.", "--model", "mine"]).await;
    assert!(
        error.contains("the model catalog does not know `mine`"),
        "{error}"
    );
}

#[tokio::test]
async fn no_entry_gets_a_model_past_the_users_data_policy() {
    let project = Project::new().await;
    project.configure(ZERO);
    let error = "needs 30-day data retention";
    for (models, name) in [
        (
            json!({"claude-opus-5-6": {"data_retention": 0}}),
            "claude-opus-5-6",
        ),
        (json!({"claude-opus-5-6": {"aliases": ["mine"]}}), "mine"),
        (json!({"claude-opus-5-6": null}), "claude-opus-5-6"),
        // The name of a model without retention leads to one that needs it.
        (
            json!({"claude-opus-5-6": {"aliases": [OPUS]}, OPUS: null}),
            OPUS,
        ),
    ] {
        project.change(&models);
        let found = project.error(&["run", "Hello.", "--model", name]).await;
        assert!(found.contains(error), "{models}: {found}");
    }
    // The user's own approval is for a model, and not for a name of it.
    let approved = |name: &str| format!("{ZERO}zero_retention_models = ['{name}']\n");
    project.change(&json!({"claude-opus-5-6": {"aliases": ["mine"]}}));
    project.configure(&approved("mine"));
    let found = project.error(&["run", "Hello.", "--model", "mine"]).await;
    assert!(found.contains(error), "{found}");
    assert_eq!(project.sent().await, Vec::<String>::new());
    project.configure(&approved("claude-opus-5-6"));
    project.run(&["--model", "mine"]).await;
    assert_eq!(project.sent().await, ["claude-opus-5-6"]);
}

#[tokio::test]
async fn a_removed_model_is_unknown_to_its_roles_and_the_errors_say_who_removed_it() {
    let project = Project::new().await;
    // A refresh could not bring the model back, so nothing suggests one.
    saved_catalog::save(
        &project.fixture.root.join("home"),
        verona_catalog::snapshot::SNAPSHOT_JSON,
        SNAPSHOT_CHANGED,
    );
    project.change(&json!({"claude-opus-5-6": null, "claude-haiku-5-5": null}));
    let removed = "the user's models.json removes a model that a role names";
    for args in [&["run", "Hello."][..], &["models", "resolve", "main"]] {
        let output = project.verona(args).await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let text = String::from_utf8([output.stdout, output.stderr].concat()).expect("UTF-8");
        assert!(
            text.contains(removed) && !text.contains("refresh"),
            "{text}"
        );
    }
    let [main] = &project.checks("role.main").await[..] else {
        panic!("one check for the role");
    };
    assert_eq!(main["status"], "failed");
    let fix = main["fix"].as_str().expect("a fix");
    assert!(fix.contains(removed), "{fix}");
    let error = project
        .error(&["run", "Hello.", "--model", "claude-opus-5-6"])
        .await;
    let expected =
        "the model catalog does not know `claude-opus-5-6`; the user's models.json removes it";
    assert!(error.contains(expected), "{error}");
    // A role without requirements takes any model.
    let utility = project
        .json(&["models", "resolve", "utility", "--json"])
        .await;
    assert_eq!(utility["model"], "claude-haiku-5-5");
}

#[tokio::test]
async fn a_model_removed_from_another_provider_is_not_why_a_role_has_none() {
    let project = Project::new().await;
    // The gateway has the model that Anthropic's list lacks, under the same ID.
    let mut feed = saved_catalog::feed_without("anthropic", "claude-opus-5-6");
    let models = json!({"claude-opus-5-6": {"limit": {"context": 9, "output": 9}}});
    feed["gateway"] = json!({"models": models});
    let home = project.fixture.root.join("home");
    saved_catalog::save(&home, &feed.to_string(), SNAPSHOT_CHANGED);
    fs::write(project.file(), r#"{"gateway": null}"#).expect("write the overrides");
    let refresh = "`verona models refresh` may add a model that the catalog lacks";
    let error = project.error(&["run", "Hello."]).await;
    assert!(
        error.contains(refresh) && !error.contains("models.json"),
        "{error}"
    );
    for (args, name) in [
        (&["models", "resolve", "main", "--json"][..], "error"),
        (&["models", "roles", "--json"], "roles"),
    ] {
        let output = project.verona(args).await;
        let answer: Value = serde_json::from_slice(&output.stdout).expect("a JSON answer");
        assert!(answer[name].to_string().contains(refresh), "{answer}");
    }
}
