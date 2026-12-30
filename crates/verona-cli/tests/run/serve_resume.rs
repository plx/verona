//! A server resumes a session on what the session recorded, also while no
//! provider can serve a new one (#1283, #1337). It also says why it cannot
//! read one (#1347, #1400), or anything else in the project (#1443).

use super::{
    BufReader, Child, ChildStdin, ChildStdout, Client, DEADLINE, Fixture, Mock, MockServer,
    ResponseTemplate, launches, method, response, start_client, timeout,
};
use crate::{project_store, responses_reply, saved_catalog};
use serde_json::{Value, json};
use std::{
    os::unix::{fs::symlink, net::UnixListener},
    path::{Path, PathBuf},
    time::Duration,
};
use verona_catalog::snapshot::{SNAPSHOT_CHANGED, SNAPSHOT_JSON};
use verona_model::id::{IdGen, Seq, SessionId, SystemIdGen};
use verona_store::{journal::Journal, layout::catalog_file};
use wiremock::matchers::path;

/// The model of `main`, which the current catalog lacks.
const MAIN: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.2-astra";

/// Answers each turn at once, on both wires.
async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(path("/v1/responses"))
        .and(method("POST"))
        .respond_with(responses_reply(&json!({
            "type":"message","id":"msg_done","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"Done.","annotations":[]}]
        })))
        .mount(&server)
        .await;
    server
}

struct Project {
    fixture: Fixture,
    server: MockServer,
    /// The directory of the user configuration.
    config: PathBuf,
}

impl Project {
    async fn new() -> Self {
        let fixture = Fixture::new();
        let config = fixture.root.join("home/config");
        std::fs::create_dir_all(&config).expect("configuration directory");
        let project = Self {
            server: provider().await,
            fixture,
            config,
        };
        project.configure("['anthropic', 'openai']", "");
        project
    }

    fn configure(&self, priority: &str, rest: &str) {
        let text = format!(
            "providers.priority.global = {priority}\n\
             providers.anthropic.roles.main.model = '{MAIN}'\n{rest}"
        );
        std::fs::write(self.config.join("config.toml"), text).expect("write configuration");
    }

    /// Records a session that ran with `arguments`.
    async fn record(&self, arguments: &[&str]) -> String {
        let url = self.server.uri();
        let output = self
            .fixture
            .command(&url)
            .env("OPENAI_API_KEY", "fixture-only-key")
            .env("OPENAI_BASE_URL", format!("{url}/v1"))
            .args(["Hello.", "-o", "json"])
            .args(arguments)
            .output()
            .await
            .expect("run");
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).expect("JSON result");
        result["session"].as_str().expect("session id").to_owned()
    }

    /// Takes everything but its creation out of the journal of `session`, as if
    /// the session had never selected a model.
    fn forget_settings(&self, session: &str) {
        let id: SessionId = session.parse().expect("session id");
        let store = project_store(&self.fixture);
        let rows = store.read_events(&id, Seq::ZERO).expect("events");
        let journal = store.session_path(&id);
        drop(store);
        std::fs::remove_file(journal).expect("remove the journal");
        let store = project_store(&self.fixture);
        store
            .append_events(&id, Seq::ZERO, &rows[..2])
            .expect("write the journal");
    }

    /// Saves a catalog that has [`MAIN`], or one that lacks it.
    fn catalog(&self, has_main: bool) {
        let text = if has_main {
            SNAPSHOT_JSON.to_owned()
        } else {
            saved_catalog::feed_without("anthropic", MAIN).to_string()
        };
        saved_catalog::save(&self.fixture.root.join("home"), &text, SNAPSHOT_CHANGED);
    }

    async fn serve(&self) -> Server {
        let url = self.server.uri();
        let mut command = self.fixture.subcommand(&url, "serve");
        command.env("OPENAI_BASE_URL", format!("{url}/v1"));
        let (child, mut client) = start_client(&mut command);
        client.initialize().await;
        Server {
            child,
            client,
            id: 1,
        }
    }

    /// The model of each request so far.
    async fn models(&self) -> Vec<String> {
        let requests = self.server.received_requests().await.expect("requests");
        let bodies = requests.iter().map(wiremock::Request::body_json::<Value>);
        bodies
            .map(|body| {
                body.expect("JSON request")["model"]
                    .as_str()
                    .unwrap()
                    .into()
            })
            .collect()
    }
}

struct Server {
    child: Child,
    client: Client<BufReader<ChildStdout>, ChildStdin>,
    id: u32,
}

impl Server {
    async fn request(&mut self, method: &str, mut params: Value) -> Value {
        self.id += 1;
        if method != "session/subscribe" {
            params["command_id"] = json!(format!("command-{}", self.id));
        }
        self.client.send(self.id, method, params).await;
        self.client.reply(self.id).await
    }

    async fn start(&mut self) -> Value {
        self.request("session/start_session", json!({})).await
    }

    async fn resume(&mut self, session: &str) -> Value {
        self.request("session/resume_session", json!({"session":session}))
            .await
    }

    /// Pins `main` of `session` to `model`.
    async fn pin(&mut self, session: &str, provider: &str, model: &str) {
        let control = json!({
            "kind":"model_override","role":"main","provider":provider,"model":model
        });
        let params = json!({"session":session,"control":control});
        let reply = self.request("session/set_control", params).await;
        assert!(reply.get("error").is_none(), "{reply}");
    }

    /// Has `session` answer a message.
    async fn ask(&mut self, project: &Project, session: &str) {
        self.send(project, session).await;
        self.client
            .until(|n| {
                n["params"]["session"] == session
                    && n["params"]["event"]["type"] == "invocation_finished"
            })
            .await;
    }

    /// Sends `session` a message that no provider can answer, and returns the
    /// error of its turn.
    async fn fail(&mut self, project: &Project, session: &str) -> String {
        self.send(project, session).await;
        let mut message = None;
        self.client
            .matching(|n| {
                let event = &n["params"]["event"];
                if n["params"]["session"] == session && event["type"] == "error" {
                    assert_eq!(event["error"]["kind"], "role_resolution", "{n}");
                    message = event["error"]["message"].as_str().map(str::to_owned);
                }
                message.is_some()
            })
            .await;
        message.expect("an error message")
    }

    /// Subscribes to `session` and sends it a message.
    async fn send(&mut self, project: &Project, session: &str) {
        let events = crate::session_events(&project.fixture, session);
        let after = events.last().expect("events").seq.get();
        let subscribe = json!({"session":session,"after":after});
        let reply = self.request("session/subscribe", subscribe).await;
        assert!(reply.get("error").is_none(), "{reply}");
        let content = json!([{"kind":"text","text":"Again."}]);
        let message = json!({"session":session,"content":content});
        // The turn can finish before the reply to the message comes.
        self.id += 1;
        let (id, mut message) = (self.id, message);
        message["command_id"] = json!(format!("command-{id}"));
        self.client.send(id, "session/send_message", message).await;
    }

    /// Stops the server and checks that it exits with code 0. A turn that failed
    /// just before does not change the code (#1388).
    async fn stop(mut self) {
        drop(self.client);
        let status = timeout(DEADLINE, self.child.wait())
            .await
            .expect("the server exits when its input closes")
            .expect("wait for the server");
        assert!(status.success());
    }
}

/// The session that a request opened.
fn opened(reply: &Value) -> &str {
    let session = reply["result"]["session"].as_str();
    session.unwrap_or_else(|| panic!("{reply}"))
}

/// The message of a request's error, which has this `kind`. The error of a
/// command is in its rejection.
fn refused<'a>(reply: &'a Value, kind: &str) -> &'a str {
    let data = &reply["error"]["data"];
    let error = data.get("error").unwrap_or(data);
    assert_eq!(error["kind"], kind, "{reply}");
    error["message"].as_str().expect("an error message")
}

/// Checks that a session which needs `main` got the reason for each provider.
fn needs_main(reply: &Value) {
    let message = refused(reply, "internal");
    for reason in [
        "no provider can serve role `main` or its fallbacks: ",
        "anthropic: claude-opus-5-5 is not in the catalog",
        "; google: unavailable (no credentials for provider `google`; checked environment \
         variable GEMINI_API_KEY",
    ] {
        assert!(message.contains(reason), "{message}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_server_resumes_sessions_and_refuses_new_ones_while_nothing_can_serve_main() {
    let project = Project::new().await;
    let first = project.record(&[]).await;
    let second = project.record(&["--model", MAIN]).await;
    let openai = project.record(&["--model", GPT]).await;
    let bare = project.record(&[]).await;
    project.forget_settings(&bare);
    assert_eq!(project.models().await, [MAIN, MAIN, GPT, MAIN]);

    // An engine build starts this MCP server once, but only after it has
    // selected a model.
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/server.py"
    ));
    let counted = format!(
        "[mcp.servers.counted]\ncommand = 'sh'\n\
         args = ['-c', 'echo launched >> launches; exec \"$1\" \"$0\" legacy', '{}', {}]\n",
        script.display(),
        json!(verona_testkit::checkout::python())
    );
    project.configure("['anthropic', 'google']", &counted);
    project.catalog(false);

    let mut server = project.serve().await;
    needs_main(&server.start().await);
    needs_main(&server.resume(&bare).await);
    assert_eq!(launches(&project.config), 0);

    // The recorded catalog has the model that the current one lacks.
    assert_eq!(opened(&server.resume(&first).await), first);
    server.ask(&project, &first).await;
    needs_main(&server.start().await);
    needs_main(&server.resume(&bare).await);

    // One engine is enough for every session that it can resume.
    assert_eq!(opened(&server.resume(&second).await), second);
    server.ask(&project, &second).await;
    assert_eq!(launches(&project.config), 1);

    let reply = server.resume(&openai).await;
    let message = refused(&reply, "internal");
    assert!(
        message.starts_with("session override for role `main` on openai cannot serve it")
            && message.contains("OPENAI_API_KEY"),
        "{message}"
    );
    // A client can still reconnect to an active session that no longer has a
    // model it can run on.
    server.pin(&second, "openai", GPT).await;
    assert_eq!(opened(&server.resume(&second).await), second);
    server.pin(&second, "anthropic", MAIN).await;
    let unknown = SystemIdGen.next_id::<SessionId>().to_string();
    let reply = server.resume(&unknown).await;
    let message = refused(&reply, "unknown_session");
    assert!(message.contains(&unknown), "{message}");
    assert_eq!(launches(&project.config), 1);

    // The next open that needs the key builds an engine that has it.
    let key = project.config.join("openai-key");
    std::fs::write(&key, "fixture-only-key").expect("write the key");
    let key = format!("credentials.openai.file = '{}'\n", key.display());
    project.configure("['anthropic', 'google']", &(key + &counted));
    assert_eq!(opened(&server.resume(&openai).await), openai);
    server.ask(&project, &openai).await;
    needs_main(&server.start().await);
    assert_eq!(launches(&project.config), 2);

    // So does the next new session, once a provider can serve it.
    project.catalog(true);
    let new = server.start().await;
    server.ask(&project, opened(&new)).await;
    assert_eq!(opened(&server.resume(&bare).await), bare);
    opened(&server.start().await);
    assert_eq!(launches(&project.config), 3);

    // The sessions that earlier engines opened are still active.
    for session in [&first, &second, &openai] {
        assert_eq!(opened(&server.resume(session).await), session);
        server.ask(&project, session).await;
    }
    assert_eq!(launches(&project.config), 3);
    assert_eq!(
        project.models().await[4..],
        [MAIN, MAIN, GPT, MAIN, MAIN, MAIN, GPT]
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_moves_a_session_whose_provider_has_no_key_to_another_model() {
    let project = Project::new().await;
    let session = project.record(&["--model", GPT]).await;
    // `main` works here, so the engine opens every session.
    let mut server = project.serve().await;
    assert_eq!(opened(&server.resume(&session).await), session);
    server.pin(&session, "anthropic", MAIN).await;
    server.ask(&project, &session).await;
    assert_eq!(project.models().await, [GPT, MAIN]);
    server.stop().await;
}

/// What the errors of `verona serve` end with, because an open session keeps
/// the providers that it has.
const RESTART: &str = "; restart `verona serve` after you fix this";

#[tokio::test(flavor = "multi_thread")]
async fn the_turn_of_a_session_whose_provider_has_no_key_names_the_key_as_the_command_line_does() {
    let project = Project::new().await;
    let pinned = project.record(&["--model", GPT]).await;
    // This session pins no model. Google has a key here, and no model for
    // `main` that the catalog knows.
    let order = "providers.priority.global=['google', 'openai']";
    let google = "providers.google.roles.main.model='no-such-model'";
    let unpinned = project.record(&["-c", order, "-c", google]).await;
    assert_eq!(project.models().await, [GPT, GPT]);

    let resumed = |session: String| {
        let url = project.server.uri();
        let mut command = project.fixture.subcommand(&url, "sessions");
        command.args(["resume", &session, "--prompt", "Again."]);
        async move {
            let output = command.output().await.expect("resume");
            assert!(!output.status.success(), "{output:?}");
            let error = String::from_utf8(output.stderr).expect("UTF-8");
            let error = error.strip_prefix("verona sessions: ").expect("one error");
            error.trim_end().to_owned()
        }
    };
    let mut server = project.serve().await;
    for (session, expected) in [
        (
            &pinned,
            "session override for role `main` on openai cannot serve it: unavailable (no \
             credentials for provider `openai`; checked environment variable OPENAI_API_KEY",
        ),
        (
            &unpinned,
            "no provider can serve role `main` or its fallbacks: google: no-such-model is not \
             in the catalog, so requirements cannot be checked; openai: unavailable (no \
             credentials for provider `openai`; checked environment variable OPENAI_API_KEY",
        ),
    ] {
        assert_eq!(opened(&server.resume(session).await), session);
        let error = server.fail(&project, session).await;
        assert!(error.starts_with(expected), "{error}");
        assert_eq!(error, resumed(session.clone()).await + RESTART);
    }

    // The open session does not find a key that is added now, as the error says.
    let key = project.config.join("openai-key");
    std::fs::write(&key, "fixture-only-key").expect("write the key");
    let key = format!("credentials.openai.file = '{}'\n", key.display());
    project.configure("['anthropic', 'openai']", &key);
    assert_eq!(opened(&server.resume(&pinned).await), pinned);
    let error = server.fail(&project, &pinned).await;
    assert!(error.ends_with(RESTART), "{error}");
    let commands = server.id;
    server.stop().await;

    let mut server = project.serve().await;
    // The session remembers the command ids of the first server.
    server.id = commands;
    assert_eq!(opened(&server.resume(&pinned).await), pinned);
    server.ask(&project, &pinned).await;
    assert_eq!(project.models().await, [GPT, GPT, GPT]);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_names_a_missing_key_file_without_its_path() {
    let project = Project::new().await;
    // The other session pins no model, so its error gives every reason.
    let pinned = project.record(&["--model", GPT]).await;
    let order = "providers.priority.global=['openai']";
    let unpinned = project.record(&["-c", order]).await;
    let key = "credentials.openai.file = '/fixture-home/ada/openai-key'\n";
    project.configure("['anthropic', 'openai']", key);
    let mut server = project.serve().await;
    for session in [&pinned, &unpinned] {
        assert_eq!(opened(&server.resume(session).await), session);
        let failed = server.fail(&project, session).await;
        let reason = "unavailable (cannot read the key file for provider `openai`: entity not \
                      found)";
        assert!(failed.ends_with(&format!("{reason}{RESTART}")), "{failed}");
        assert!(!failed.contains("ada"), "{failed}");
    }
    server.stop().await;

    // The person at the command line reads which file it is.
    let url = project.server.uri();
    let mut resume = project.fixture.subcommand(&url, "sessions");
    resume.args(["resume", &pinned, "--prompt", "Again."]);
    let output = resume.output().await.expect("resume");
    let error = String::from_utf8(output.stderr).expect("UTF-8");
    assert!(error.contains("/fixture-home/ada/openai-key"), "{error}");
}

/// The engine is not built if it cannot serve `main` or the session to resume.
/// That error comes from the server and not from the engine (#1443).
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_open_names_a_key_file_and_a_helper_without_their_paths() {
    let project = Project::new().await;
    let pinned = project.record(&["--model", GPT]).await;
    let order = "providers.priority.global=['openai', 'google']";
    let unpinned = project.record(&["-c", order]).await;
    let keys = "credentials.openai.file = '/fixture-home/ada/openai-key'\n\
                credentials.google.helper = ['/fixture-home/ada/google-key']\n";
    project.configure("['google', 'openai']", keys);

    let file = "openai: unavailable (cannot read the key file for provider `openai`: entity not \
                found)";
    let override_file = "on openai cannot serve it: unavailable (cannot read the key file for \
                         provider `openai`: entity not found)";
    let helper = "google: unavailable (cannot run helper `google-key` for provider `google`: \
                  entity not found)";
    let mut server = project.serve().await;
    let started = server.start().await;
    let resumed = server.resume(&unpinned).await;
    let overridden = server.resume(&pinned).await;
    for (reply, reasons) in [
        (&started, &[file, helper][..]),
        (&resumed, &[file, helper]),
        (&overridden, &[override_file]),
    ] {
        let message = refused(reply, "internal");
        for reason in reasons {
            assert!(message.contains(reason), "{message}");
        }
        assert!(!message.contains("ada"), "{message}");
    }
    server.stop().await;

    // The person at the command line reads which file it is.
    let url = project.server.uri();
    for session in [&pinned, &unpinned] {
        let mut resume = project.fixture.subcommand(&url, "sessions");
        resume.args(["resume", session, "--prompt", "Again."]);
        let output = resume.output().await.expect("resume");
        let error = String::from_utf8(output.stderr).expect("UTF-8");
        assert!(error.contains("/fixture-home/ada/openai-key"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_and_a_command_name_a_failed_credential_helper_without_its_output() {
    let project = Project::new().await;
    let session = project.record(&["--model", GPT]).await;
    let helper = "credentials.openai.helper = \
                  ['sh', '-c', 'echo helper-secret; echo helper-secret >&2; exit 1']\n";
    project.configure("['anthropic', 'openai']", helper);
    let commands = project.fixture.root.join(".verona/commands");
    std::fs::create_dir_all(&commands).expect("commands directory");
    // Only a command with a result contract checks its role at once.
    let check =
        "---\ndescription: Check\nrole: main\nresult_contract: {type: boolean}\n---\nCheck.";
    std::fs::write(commands.join("check.md"), check).expect("write the command");
    let mut server = project.serve().await;
    assert_eq!(opened(&server.resume(&session).await), session);
    let invoke = json!({"session":session,"name":"check"});
    let reply = server.request("session/invoke_command", invoke).await;
    let rejected = refused(&reply, "invalid_command");
    let failed = server.fail(&project, &session).await;
    assert_eq!(failed, rejected);
    assert!(
        failed.contains("helper `sh` for provider `openai` failed") && failed.ends_with(RESTART),
        "{failed}"
    );
    assert!(!failed.contains("helper-secret"), "{failed}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_that_waits_for_the_build_of_a_new_session_does_not_get_its_error() {
    let project = Project::new().await;
    let session = project.record(&[]).await;
    let helper = "echo launched >> \"$0/launches\"; \
        while [ ! -e \"$0/release\" ]; do sleep 0.02; done; exit 1";
    let config = project.config.display();
    let google = format!("credentials.google.helper = ['sh', '-c', '{helper}', '{config}']\n");
    project.configure("['anthropic', 'google']", &google);
    project.catalog(false);

    let mut server = project.serve().await;
    let start = json!({"command_id":"start"});
    let client = &mut server.client;
    client.send(2, "session/start_session", start).await;
    timeout(DEADLINE, async {
        while launches(&project.config) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the open runs the credential helper");
    let resume = json!({"command_id":"resume","session":session});
    client.send(3, "session/resume_session", resume).await;
    // Requests are dispatched in order, so the resume waits for the build once
    // this one is answered.
    client
        .send(4, "session/unsubscribe", json!({"session":session}))
        .await;
    client.until(|n| n["id"] == 4).await;
    std::fs::write(project.config.join("release"), "").expect("release the helper");
    let mut replies = [Value::Null, Value::Null];
    client
        .matching(|n| {
            for (id, reply) in [2, 3].into_iter().zip(&mut replies) {
                if n["id"] == id {
                    *reply = n.clone();
                }
            }
            replies.iter().all(|reply| !reply.is_null())
        })
        .await;
    let message = refused(&replies[0], "internal");
    assert!(message.contains("is not in the catalog"), "{message}");
    assert_eq!(opened(&replies[1]), session);
    assert_eq!(launches(&project.config), 2);
    server.stop().await;
}

/// Checks what a client hears that names an unfinished session, and one of
/// each session in `unreadable`, which comes with the reason.
async fn refuses_unreadable_sessions(
    server: &mut Server,
    unfinished: &str,
    unreadable: &[(String, &str)],
) {
    for method in ["session/subscribe", "session/resume_session"] {
        let reply = server.request(method, json!({"session":unfinished})).await;
        let message = refused(&reply, "unknown_session");
        assert_eq!(message, format!("session {unfinished} has no events"));

        for (session, reason) in unreadable {
            let reply = server.request(method, json!({"session":session})).await;
            let message = refused(&reply, "storage");
            let reading = format!("reading session {session}: ");
            assert!(message.starts_with(&reading), "{message}");
            assert!(message.contains(reason), "{message}");
            assert!(!message.contains('/'), "{message}");
        }
    }
}

pub(super) fn mkfifo(path: &Path) -> std::io::Result<()> {
    let made = std::process::Command::new("mkfifo").arg(path).status()?;
    assert!(made.success(), "mkfifo failed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_hears_why_a_session_cannot_be_read() {
    let project = Project::new().await;
    let session = project.record(&[]).await;
    let store = project_store(&project.fixture);
    let place = |write: &dyn Fn(&Path) -> std::io::Result<()>| {
        let id = SystemIdGen.next_id::<SessionId>();
        write(&store.session_path(&id)).expect("write a session file");
        id.to_string()
    };
    let unfinished = place(&|path| std::fs::write(path, ""));
    // The system refuses to open a socket, for root too.
    let sockets = tempfile::tempdir().expect("create a directory");
    let socket = sockets.path().join("socket");
    let _listener = UnixListener::bind(&socket).expect("bind a socket");
    let unreadable = [
        (
            place(&|path| std::fs::write(path, "not a database")),
            "file is not a database",
        ),
        (
            place(&|path| symlink(&socket, path)),
            "unable to open database file",
        ),
        // SQLite would wait for a writer before it opens a named pipe.
        (place(&mkfifo), "unable to open database file"),
        // The system cannot say what is behind a link to itself.
        (
            place(&|path| symlink(path, path)),
            "cannot check whether the session's file exists: ",
        ),
    ];
    drop(store);

    // No engine is built at first. The one that resumes `session` cannot serve
    // a new session, so the server reads each other session before it opens it.
    project.configure("['anthropic', 'google']", "");
    project.catalog(false);
    let mut server = project.serve().await;
    refuses_unreadable_sessions(&mut server, &unfinished, &unreadable).await;
    assert_eq!(opened(&server.resume(&session).await), session);
    refuses_unreadable_sessions(&mut server, &unfinished, &unreadable).await;
    server.stop().await;

    // This engine opens every session itself.
    project.catalog(true);
    let mut server = project.serve().await;
    refuses_unreadable_sessions(&mut server, &unfinished, &unreadable).await;
    assert_eq!(opened(&server.resume(&session).await), session);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_hears_why_the_project_cannot_be_opened() {
    let project = Project::new().await;
    let session = project.record(&[]).await;
    let store = project_store(&project.fixture);
    let [catalog, sessions] = [catalog_file(store.dir()), store.sessions_dir()];
    drop(store);

    // The system opens a named pipe for reading and writing, for root too, so
    // the store has to refuse it.
    std::fs::remove_file(&catalog).expect("remove the catalog");
    mkfifo(&catalog).expect("make a pipe");
    let reason = "SQLite error in the catalog: Error code 14: unable to open database file";
    let mut server = project.serve().await;
    let started = server.start().await;
    assert_eq!(refused(&started, "internal"), reason);
    let resumed = server.resume(&session).await;
    assert_eq!(refused(&resumed, "internal"), reason);
    // Without a model for `main`, the server reads the session before it
    // builds an engine.
    project.catalog(false);
    project.configure("['anthropic', 'google']", "");
    let resumed = server.resume(&session).await;
    assert_eq!(refused(&resumed, "internal"), reason);
    project.catalog(true);
    std::fs::remove_file(&catalog).expect("remove the pipe");
    assert_eq!(opened(&server.resume(&session).await), session);

    // A start looks for its command in the other sessions. A file in the place
    // of their directory stops root too.
    let moved = sessions.with_extension("moved");
    std::fs::rename(&sessions, &moved).expect("move the sessions");
    std::fs::write(&sessions, "").expect("write a file in their place");
    let started = server.start().await;
    assert_eq!(
        refused(&started, "storage"),
        "cannot read the sessions directory: Not a directory (os error 20)"
    );
    std::fs::remove_file(&sessions).expect("remove the file");
    std::fs::rename(&moved, &sessions).expect("move the sessions back");
    opened(&server.start().await);
    server.stop().await;
}
