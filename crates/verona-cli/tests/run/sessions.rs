//! Session discovery and continuation through the executable (#294).

use super::*;

fn json_output(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON output")
}

fn sessions(f: &Fixture, url: &str, read_only: bool) -> Command {
    let mut cmd = f.subcommand(url, "sessions");
    if read_only {
        cmd.env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY");
    }
    cmd
}

async fn read(f: &Fixture, args: &[&str]) -> Value {
    let out = sessions(f, "", true)
        .args(args)
        .arg("--json")
        .output()
        .await
        .expect("run read-only view");
    json_output(&out)
}

async fn start(f: &Fixture, url: &str, prompt: &str) -> Value {
    let out = f
        .command(url)
        .args([prompt, "-o", "json"])
        .output()
        .await
        .expect("start a fixture session");
    json_output(&out)
}

#[tokio::test]
async fn sessions_list_show_and_resume_continue_the_selected_journal() {
    let f = Fixture::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(4)
        .mount(&server)
        .await;
    let url = server.uri();
    assert_eq!(
        json_output(
            &sessions(&f, &url, true)
                .args(["list", "--json"])
                .output()
                .await
                .unwrap()
        ),
        json!([])
    );
    assert!(!f.root.join("home").exists());
    let first = start(&f, &url, "original first prompt").await;
    let second = start(&f, &url, "unrelated second prompt").await;
    let id = first["session"].as_str().unwrap();
    let listed = json_output(
        &sessions(&f, &url, true)
            .args(["list", "--status", "active", "--limit", "1", "--json"])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(listed[0]["session"], second["session"]);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let summary = json_output(
        &sessions(&f, &url, true)
            .args(["show", id, "--json"])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(summary["invocations"], 1);
    assert_eq!(summary["status"], "active");
    let again = json_output(
        &sessions(&f, &url, false)
            .args(["resume", id, "--prompt", "continue first", "--json"])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(again["session"], first["session"]);
    assert_eq!(again["text"], "Hello.");
    let latest = json_output(
        &sessions(&f, &url, false)
            .args([
                "resume",
                "--latest",
                "--prompt",
                "latest continued",
                "--json",
            ])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(latest["session"], first["session"]);
    let summary = json_output(
        &sessions(&f, &url, true)
            .args(["show", id, "--json"])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(summary["invocations"], 3);
    let requests = server.received_requests().await.unwrap();
    let history = String::from_utf8_lossy(&requests.last().unwrap().body);
    assert!(
        history.contains("original first prompt")
            && history.contains("continue first")
            && history.contains("latest continued")
    );
    assert!(!history.contains("unrelated second prompt"));
    // Both cold resumes use the original selection. Neither session ran a check.
    let rows = session_events(&f, id);
    assert_eq!(policy_selections(&rows).len(), 1);
    let other = session_events(&f, second["session"].as_str().unwrap());
    assert_eq!(policy_selections(&other).len(), 1);
}

#[tokio::test]
async fn a_session_resumed_without_its_providers_key_names_what_to_set() {
    let f = Fixture::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    let url = server.uri();
    let pin = ["--model", "claude-opus-5-5"];
    // With `--model` the session pins its provider, so no other key helps.
    // Without it, any provider in the recorded priority order can take over.
    for (args, error, keys) in [
        (
            &pin[..],
            "verona sessions: session override for role `main` on anthropic cannot serve it: \
             unavailable (no credentials for provider `anthropic`; checked environment variable \
             ANTHROPIC_API_KEY",
            [1, 0, 0],
        ),
        (
            &[],
            "verona sessions: no provider can serve role `main` or its fallbacks: \
             anthropic: unavailable (no credentials for provider `anthropic`; checked \
             environment variable ANTHROPIC_API_KEY",
            [1, 1, 1],
        ),
    ] {
        let run = json_output(
            &f.command(&url)
                .args(args)
                .args(["hello", "-o", "json"])
                .output()
                .await
                .unwrap(),
        );
        let refused = sessions(&f, &url, true)
            .args(["resume", run["session"].as_str().unwrap()])
            .args(["--prompt", "Again."])
            .output()
            .await
            .unwrap();
        assert_eq!(refused.status.code(), Some(1));
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(stderr.starts_with(error), "{stderr}");
        assert_eq!(
            ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"]
                .map(|variable| stderr.matches(variable).count()),
            keys,
            "{stderr}"
        );
    }
}

/// A provider that is overloaded and asks for an hour's wait, so that its
/// cooldown does not end while a test runs.
async fn overloaded(requests: u64) -> MockServer {
    let server = MockServer::start().await;
    let error = json!({"type":"overloaded_error","message":"Busy."});
    let reply = ResponseTemplate::new(529)
        .insert_header("retry-after", "3600")
        .set_body_json(json!({"type":"error","error":error}));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(reply)
        .expect(requests)
        .mount(&server)
        .await;
    server
}

/// Why the one failed request of `session` keeps its provider from being used.
fn cooldown(f: &Fixture, session: &str) -> String {
    use verona_core::{retry::TransportAttempt, roles::HealthChange};
    use verona_model::id::ObjectRef;
    use verona_store::objects::ObjectStore;
    let store = project_store(f);
    let events = session_events(f, session);
    let [attempt] = events
        .iter()
        .filter_map(|event| event.data["progress"]["attempt_ref"].as_str())
        .collect::<Vec<_>>()[..]
    else {
        panic!("one request")
    };
    let attempt: ObjectRef = attempt.parse().expect("the recorded attempt");
    let attempt = store.objects().get(attempt.as_digest()).unwrap();
    let attempt: TransportAttempt = serde_json::from_slice(&attempt.bytes).unwrap();
    let Some(HealthChange::CoolingDown(outage)) = attempt.provider_health else {
        panic!("a cooldown")
    };
    // The error gives the first whole second at which the cooldown is over.
    let end = (outage.retry_at.as_millis() + 999).div_euclid(1000);
    format!(
        "unavailable (overloaded on invocation {} in session {session}, cooling down until {})",
        outage.invocation,
        jiff::Timestamp::from_second(end).unwrap()
    )
}

#[tokio::test]
async fn a_session_resumed_during_a_cooldown_names_the_provider_and_when_it_ends() {
    let f = Fixture::new();
    let server = overloaded(2).await;
    let url = server.uri();
    // The command line also shows the path of a key file that is missing.
    let key = f.root.join("no-such-key");
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).unwrap();
    let credentials = format!("credentials.openai.file = '{}'\n", key.display());
    std::fs::write(config.join("config.toml"), credentials).unwrap();
    let openai = format!(
        "; openai: unavailable (cannot read key file {} for provider `openai`: ",
        key.display()
    );
    let pin = ["--model", "claude-opus-5-5"];
    for (args, start, others) in [
        (
            &[][..],
            "no provider can serve role `main` or its fallbacks: anthropic: ",
            openai.as_str(),
        ),
        (
            &pin,
            "session override for role `main` on anthropic cannot serve it: ",
            "",
        ),
    ] {
        let mut run = f.command(&url);
        run.args(args).args(["hello", "-o", "json"]);
        let run = run.output().await.unwrap();
        assert_eq!(run.status.code(), Some(1));
        let run: Value = serde_json::from_slice(&run.stdout).unwrap();
        let session = run["session"].as_str().unwrap();
        let expected = format!("{start}{}{others}", cooldown(&f, session));

        let mut resume = sessions(&f, &url, false);
        resume.args(["resume", session, "--prompt", "Again.", "--json"]);
        let refused = resume.output().await.unwrap();
        assert_eq!(refused.status.code(), Some(1));
        let result: Value = serde_json::from_slice(&refused.stdout).unwrap();
        let error = result["error"].as_str().unwrap();
        assert!(error.starts_with(&expected), "{error}\n{expected}");
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert_eq!(stderr, format!("verona run: {error}\n"));
    }
}

#[tokio::test]
async fn a_session_resumed_after_a_network_failure_calls_its_provider_again() {
    let f = Fixture::new();
    let server = MockServer::start().await;
    let messages = || Mock::given(method("POST")).and(path("/v1/messages"));
    // The run sends its request three times. Each time the connection breaks.
    messages()
        .respond_with_err(|_: &wiremock::Request| {
            std::io::Error::from(std::io::ErrorKind::ConnectionReset)
        })
        .up_to_n_times(3)
        .expect(3)
        .mount(&server)
        .await;
    messages()
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let url = server.uri();
    let mut run = f.command(&url);
    let run = run.args(["hello", "-o", "json"]).output().await.unwrap();
    assert_eq!(run.status.code(), Some(1));
    let run: Value = serde_json::from_slice(&run.stdout).unwrap();
    let error = run["error"].as_str().unwrap();
    assert!(error.contains("network error"), "{error}");

    let mut resume = sessions(&f, &url, false);
    resume.args(["resume", run["session"].as_str().unwrap()]);
    resume.args(["--prompt", "Again.", "--json"]);
    let answer = json_output(&resume.output().await.unwrap());
    assert_eq!(answer["session"], run["session"]);
    assert_eq!(answer["text"], "Hello.");
}

fn archive_with_stale_catalog(f: &Fixture, archived: &str) -> (PathBuf, Vec<u8>) {
    use std::sync::Arc;
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_store::{catalog::ModelIndexer, journal::Journal, layout::ProjectStore};
    let id: SessionId = archived.parse().expect("session archive fixture");
    let project = StorageLayout::under_home(f.root.join("home"))
        .project_data(&ProjectIdentity::resolve(&f.root).expect("session archive fixture"))
        .expect("project data");
    // Capture the catalog at the moment both sessions were active. Replace
    // it below after the seal commits to simulate the crash window.
    let catalog = project.dir().join(verona_store::layout::CATALOG_FILE);
    let outdated = std::fs::read(&catalog).expect("session archive fixture");
    let store =
        ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).expect("session archive fixture");
    let named = store
        .rename_session(
            id,
            store.head(&id).expect("session archive fixture"),
            "Release Notes".into(),
        )
        .expect("session archive fixture");
    store
        .archive_session(
            id,
            named.applied_through_seq.expect("session archive fixture"),
        )
        .expect("session archive fixture");
    drop(store);
    std::fs::write(&catalog, &outdated).expect("session archive fixture");

    (catalog, outdated)
}

#[tokio::test]
async fn sealed_sessions_keep_their_titles_and_never_win_latest_active() {
    let f = Fixture::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&server)
        .await;
    let url = server.uri();
    let active = start(&f, &url, "open work").await;
    let closed = start(&f, &url, "finished work").await;
    let archived = closed["session"].as_str().unwrap();
    let (catalog, outdated) = archive_with_stale_catalog(&f, archived);
    let rows = read(&f, &["list", "--status", "sealed", "--title", "RELEASE"]).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["session"], archived);
    assert_eq!(
        read(&f, &["show", archived]).await["sealed"]["reason"],
        "archived"
    );
    assert_eq!(std::fs::read(&catalog).unwrap(), outdated);
    // No catalog row need exist yet. The read-only list still discovers
    // both durable journals and leaves the derived DB absent.
    std::fs::remove_file(&catalog).unwrap();
    assert_eq!(read(&f, &["list"]).await.as_array().unwrap().len(), 2);
    assert!(!catalog.exists());
    std::fs::write(&catalog, &outdated).unwrap();
    let rejected = sessions(&f, &url, false)
        .args(["resume", archived, "--prompt", "should stay sealed"])
        .output()
        .await
        .unwrap();
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("sealed"));

    // An ambient edit cannot change the stored model choice or epoch instructions.
    std::fs::create_dir_all(f.root.join(".verona")).unwrap();
    std::fs::write(
        f.root.join(".verona/config.toml"),
        "[providers.anthropic.roles.main]\nmodel='changed-after-start'\n",
    )
    .unwrap();
    std::fs::write(
        f.root.join("AGENTS.md"),
        "Replacement instruction after the first run.",
    )
    .unwrap();
    let mut child = sessions(&f, &url, false)
        .args(["resume", "--latest", "--json"])
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"continue open work")
        .await
        .unwrap();
    assert_eq!(
        json_output(&child.wait_with_output().await.unwrap())["session"],
        active["session"]
    );
    let requests = server.received_requests().await.unwrap();
    let original: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let last: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(last["model"], original["model"]);
    assert_eq!(last["system"], original["system"]);
    let other = f.root.join("other");
    std::fs::create_dir(&other).unwrap();
    assert_eq!(
        read(&f, &["list", "-C", other.to_str().unwrap()]).await,
        json!([])
    );
    let wrong = sessions(&f, &url, false)
        .args([
            "resume",
            archived,
            "-C",
            other.to_str().unwrap(),
            "--prompt",
            "test",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(wrong.status.code(), Some(1));
}

#[tokio::test]
async fn a_resumed_session_checks_the_current_checkout_trust_before_running_tools() {
    let f = Fixture::new();
    let config = f.root.join(".verona");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[permissions]\nallow=['Bash(printf:*)']\n",
    )
    .unwrap();
    let server = MockServer::start().await;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST")).and(path("/v1/messages"))
        .respond_with(move |_: &wiremock::Request| {
            let index = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let text = if index.is_multiple_of(2) {
                response_with(
                    &json!({"type":"tool_use","id":format!("trust-{index}"),"name":"shell","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"command":"printf 'fixture allowed'"}"#}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(text,"text/event-stream")
        }).expect(4).mount(&server).await;
    let cmd = |decision| {
        let mut c = f.subcommand("", "trust");
        c.arg(decision);
        c
    };
    assert!(cmd("--yes").output().await.unwrap().status.success());
    let url = server.uri();
    let first = json_output(
        &f.command(&url)
            .env("SHELL", "/bin/sh")
            .args(["Call the fixture shell.", "-o", "json"])
            .output()
            .await
            .unwrap(),
    );
    assert!(cmd("--revoke").output().await.unwrap().status.success());
    let id = first["session"].as_str().unwrap();
    let resumed = json_output(
        &sessions(&f, &url, false)
            .env("SHELL", "/bin/sh")
            .args([
                "resume",
                id,
                "--prompt",
                "Try the same operation again.",
                "--json",
            ])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(resumed["session"], id);
    let requests = server.received_requests().await.unwrap();
    for (index, allowed) in [(1, true), (3, false)] {
        let body: Value = requests[index].body_json().unwrap();
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let result = &last["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(
            !result["is_error"].as_bool().unwrap_or(false),
            allowed,
            "{result}"
        );
    }
}

#[tokio::test]
async fn a_session_recorded_for_another_project_is_not_resumed() {
    use verona_model::session::{ProjectBasis, SessionProjectAssigned};
    use verona_store::sessions::SessionStart;

    let f = Fixture::new();
    let id: SessionId = SystemIdGen.next_id();
    let start = SessionStart {
        project: SessionProjectAssigned {
            project_id: "another-0123456789abcdef".into(),
            basis: ProjectBasis::Declared,
            working_directory: None,
            source: None,
        },
        config: Vec::new(),
        title: None,
    };
    project_store(&f)
        .create_session(id, start)
        .expect("record a session of another project");
    let refused = sessions(&f, "http://127.0.0.1:9", false)
        .args(["resume", &id.to_string(), "--prompt", "Go on."])
        .output()
        .await
        .expect("run the command");
    assert_eq!(refused.status.code(), Some(1));
    let error = String::from_utf8_lossy(&refused.stderr);
    let expected = format!("session {id} belongs to a different project");
    assert!(error.contains(&expected), "{error}");
}
