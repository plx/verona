//! The prompt, inspector and warnings expose the checkout's live Git state (#191, #1066).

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

#[tokio::test]
async fn telemetry_distinguishes_unreadable_git_state_from_a_missing_repository() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&model)
        .await;
    let f = Fixture::new();
    let outside = f
        .subcommand(&model.uri(), "inspect")
        .args(["git", "--json"])
        .output()
        .await
        .unwrap();
    assert!(!outside.status.success());
    let stderr = String::from_utf8_lossy(&outside.stderr);
    assert!(stderr.contains("is not in a Git working tree"), "{stderr}");
    let ordinary = f
        .command(&model.uri())
        .args(["Read the greeting.", "--log-level=warn"])
        .output()
        .await
        .unwrap();
    assert!(ordinary.status.success(), "{ordinary:?}");
    assert!(ordinary.stderr.is_empty(), "{ordinary:?}");

    let init = std::process::Command::new("git")
        .current_dir(&f.root)
        .args(["init", "-b", "fixture-branch"])
        .output()
        .unwrap();
    assert!(init.status.success());
    // Discovery finds the repository; reading its status then fails.
    std::fs::write(f.root.join(".git/index"), "DIRC not an index").unwrap();
    let cwd = f.root.canonicalize().unwrap();
    let inspection = f
        .subcommand(&model.uri(), "inspect")
        .args(["git", "--json", "--quiet", "-C"])
        .arg(&cwd)
        .output()
        .await
        .unwrap();
    assert_eq!(inspection.status.code(), Some(1));
    assert_eq!(inspection.stdout, b"");
    let stderr = String::from_utf8_lossy(&inspection.stderr);
    let cause = stderr.trim_end().strip_prefix("verona inspect: ").unwrap();
    assert!(
        cause
            .strip_prefix("reading Git status: ")
            .is_some_and(|s| !s.is_empty()),
        "{stderr}"
    );
    assert!(!stderr.contains("not in a Git working tree"), "{stderr}");

    let answer = f
        .command(&model.uri())
        .args(["Read the greeting.", "-o", "json", "--log-level=warn"])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&answer.stderr);
    assert!(answer.status.success(), "{stderr}");
    let result: Value = serde_json::from_slice(&answer.stdout).unwrap();
    assert_eq!(result["status"], "completed");
    let message = "could not read the Git state of the working directory";
    assert!(stderr.contains(message), "{stderr}");
    let logged = f
        .command(&model.uri())
        .args([
            "Read the greeting.",
            "--log-level=warn",
            "--log-format=json",
            "--log-file=git.log",
        ])
        .output()
        .await
        .unwrap();
    assert!(logged.status.success(), "{logged:?}");
    assert!(logged.stderr.is_empty(), "{logged:?}");
    assert_eq!(logged.stdout, b"Hello.\n");
    let event: Value = serde_json::from_slice(&std::fs::read(f.root.join("git.log")).unwrap())
        .expect("exactly one warning");
    assert_eq!(event["target"], "verona::run::setup");
    assert_eq!(event["level"], "WARN");
    assert_eq!(event["fields"]["message"], message);

    // #1071 will replace the logged path and chain with a private path
    // and a typed failure. The inspector still owes the user the cause.
    assert!(stderr.contains("reading Git status: "), "{stderr}");
    assert_eq!(event["fields"]["cwd"], cwd.display().to_string());
    assert_eq!(event["fields"]["error"], cause);

    let requests = model.received_requests().await.unwrap();
    let outside: Value = requests[0].body_json().unwrap();
    assert!(
        outside["system"]
            .to_string()
            .contains("<git>not a git repository</git>")
    );
    for request in &requests[1..] {
        let body: Value = request.body_json().unwrap();
        let system = body["system"].to_string();
        assert!(system.contains("git state could not be read"), "{system}");
        assert!(!system.contains("not a git repository"), "{system}");
        assert!(!system.contains("fixture-branch"), "{system}");
    }
}
