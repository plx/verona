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
    assert!(!f.0.join("home").exists());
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
}

#[tokio::test]
async fn sealed_sessions_keep_their_titles_and_never_win_latest_active() {
    use std::sync::Arc;
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_store::{catalog::ModelIndexer, journal::Journal, layout::ProjectStore};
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
    let id: SessionId = archived.parse().unwrap();
    let project = StorageLayout::under_home(f.0.join("home"))
        .project_data(&ProjectIdentity::resolve(&f.0).unwrap());
    let store = ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).unwrap();
    let named = store
        .rename_session(id, store.head(archived).unwrap(), "Release Notes".into())
        .unwrap();
    store
        .archive_session(id, named.applied_through_seq.unwrap())
        .unwrap();
    drop(store);
    let rows = read(&f, &["list", "--status", "sealed", "--title", "RELEASE"]).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["session"], archived);
    assert_eq!(
        read(&f, &["show", archived]).await["sealed"]["reason"],
        "archived"
    );
    let rejected = sessions(&f, &url, false)
        .args(["resume", archived, "--prompt", "should stay sealed"])
        .output()
        .await
        .unwrap();
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("sealed"));

    // An ambient edit cannot change the stored model choice or epoch instructions.
    std::fs::create_dir_all(f.0.join(".verona")).unwrap();
    std::fs::write(
        f.0.join(".verona/config.toml"),
        "[providers.anthropic.roles.main]\nmodel='changed-after-start'\n",
    )
    .unwrap();
    std::fs::write(
        f.0.join("AGENTS.md"),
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
    let other = f.0.join("other");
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
