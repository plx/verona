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
    let first = json_output(
        &f.command(&url)
            .args(["original first prompt", "-o", "json"])
            .output()
            .await
            .unwrap(),
    );
    let second = json_output(
        &f.command(&url)
            .args(["unrelated second prompt", "-o", "json"])
            .output()
            .await
            .unwrap(),
    );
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
