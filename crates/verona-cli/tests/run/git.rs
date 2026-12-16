//! The prompt and JSON inspector expose the checkout's live Git state (#191).

use super::*;

#[tokio::test]
async fn git_inspector_works_before_a_session_and_the_model_receives_the_change_summary() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&model)
        .await;
    let f = Fixture::new();
    let init = std::process::Command::new("git")
        .current_dir(&f.root)
        .args(["init", "-b", "fixture-branch"])
        .output()
        .unwrap();
    assert!(init.status.success());
    let user = f.root.join("user");
    std::fs::create_dir_all(user.join(".config/git")).unwrap();
    std::fs::write(user.join(".config/git/ignore"), "generated.log\n").unwrap();
    std::fs::write(f.root.join("generated.log"), "ignored globally").unwrap();
    std::fs::write(f.root.join(".gitignore"), "home/\nuser/\n").unwrap();
    let inspection = f
        .subcommand(&model.uri(), "inspect")
        .env("XDG_CONFIG_HOME", user.join(".config"))
        .args(["git", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        inspection.status.success(),
        "{}",
        String::from_utf8_lossy(&inspection.stderr)
    );
    let git: Value = serde_json::from_slice(&inspection.stdout).unwrap();
    assert_eq!(git["branch"], "fixture-branch");
    assert_eq!(git["commit"], Value::Null);
    assert_eq!(git["untracked"], 2);
    let answer = f
        .command(&model.uri())
        .env("XDG_CONFIG_HOME", user.join(".config"))
        .args(["Read the greeting.", "--output-format", "json"])
        .output()
        .await
        .unwrap();
    assert!(
        answer.status.success(),
        "{}",
        String::from_utf8_lossy(&answer.stderr)
    );
    let calls = model.received_requests().await.unwrap();
    let body: Value = calls[0].body_json().unwrap();
    let system = body["system"].to_string();
    assert!(system.contains("fixture-branch"));
    assert!(system.contains("2 untracked"), "{system}");
}
