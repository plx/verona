//! Isolated credential CLI behavior (#164).

#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process, and the thread that plays a failing session bus ends with the test process"
)]

use std::process::{Command, Output};

use tempfile::TempDir;

fn command(home: &TempDir) -> Command {
    let mut cmd = Command::new(verona_testkit::binary_path!("verona"));
    cmd.env_clear()
        .env("VERONA_HOME", home.path())
        .env("HOME", home.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", home.path().join("absent-bus").display()),
        )
        .current_dir(home.path());
    cmd
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn login_rejects_bad_endpoints_without_echoing_them_or_touching_the_store() {
    let home = TempDir::new().unwrap();
    let valid = "https://example.invalid/oauth?tenant=1";
    for (flag, invalid) in [
        ("--token-url", "https://user:private@example.invalid/token"),
        ("--authorization-url", "http://example.invalid/private"),
        ("--device-url", "https://example.invalid/device#private"),
        ("--device-url", "--private"),
    ] {
        let mut cmd = command(&home);
        cmd.args(["credentials", "login", "fixture", "--client-id", "example"]);
        if flag == "--token-url" {
            cmd.args(["--device-url", valid]);
        } else {
            cmd.args(["--token-url", valid]);
        }
        let out = cmd.args([flag, invalid]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{}", text(&out));
        assert!(text(&out).contains(flag));
        assert!(!text(&out).contains("private"));
        assert!(!home.path().join("data/credentials").exists());
    }
}

/// The binary really pauses between two polls, for 2 and then 4 seconds. An
/// `interval` of 0 would make each pause 5 seconds (#1514).
#[tokio::test(flavor = "multi_thread")]
async fn a_device_login_says_on_standard_error_why_no_token_comes_yet() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    let server = MockServer::start().await;
    let verify = format!("{}/verify", server.uri());
    Mock::given(path("/device"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "device_code": "private-device",
            "user_code": "USER-123",
            "verification_uri": verify,
            "expires_in": 600,
            "interval": 1
        })))
        .mount(&server)
        .await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(503).set_body_string("private"))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(path("/token"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": "access_denied"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let home = TempDir::new().unwrap();
    let output = command(&home)
        .args(["credentials", "login", "fixture", "--client-id", "example"])
        .args(["--device-url", &format!("{}/device", server.uri())])
        .args(["--token-url", &format!("{}/token?private", server.uri())])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("Open {verify} in your browser and enter USER-123.\n")
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "verona credentials: the OAuth service is temporarily unavailable. \
         Verona asks the --token-url endpoint again until the code expires.\n\
         verona credentials: OAuth authorization was declined\n"
    );
}

#[test]
fn login_stops_before_it_shows_an_address_if_a_proxy_variable_cannot_be_read() {
    let home = TempDir::new().unwrap();
    for flag in ["--authorization-url", "--device-url"] {
        let out = command(&home)
            .env("ALL_PROXY", "socks9://user:synthetic@127.0.0.1:1")
            .args(["credentials", "login", "fixture", "--client-id", "example"])
            .args(["--token-url", "https://127.0.0.1:1/token"])
            .args([flag, "https://127.0.0.1:1/sign-in"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{flag}");
        assert_eq!(
            text(&out),
            "verona credentials: cannot read a proxy address in `ALL_PROXY`; \
             correct the value or unset the variable\n",
            "{flag}"
        );
    }
}

#[test]
fn listing_an_empty_home_never_initializes_or_prompts_for_a_keychain() {
    let home = TempDir::new().unwrap();
    let output = command(&home)
        .args(["credentials", "list"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(text(&output), "");
    assert!(!home.path().join("data/credentials").exists());
    let output = command(&home)
        .args(["credentials", "remove", "missing"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(text(&output).contains("not found"));
    assert!(!home.path().join("data/credentials").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn headless_cli_stores_resolves_lists_and_removes_a_synthetic_key() {
    use std::{io::Write, process::Stdio};
    let home = TempDir::new().unwrap();
    let value = "a-synthetic-test-credential";
    let mut add = command(&home)
        .args(["credentials", "add", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(add.stdin.take().unwrap(), "{value}").unwrap();
    let output = add.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(text(&output).contains("private Linux credential file"));
    assert!(!text(&output).contains(value));
    let list = command(&home)
        .args(["credentials", "list"])
        .output()
        .unwrap();
    assert!(list.status.success());
    assert_eq!(text(&list), "openai\n");
    let doctor = command(&home).args(["doctor", "--json"]).output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "credentials.openai")
        .unwrap();
    assert_eq!(check["status"], "ok");
    assert!(
        check["message"]
            .as_str()
            .unwrap()
            .contains("credential store")
    );
    assert!(!text(&doctor).contains(value));
    let remove = command(&home)
        .args(["credentials", "remove", "openai"])
        .output()
        .unwrap();
    assert!(remove.status.success());
    assert!(!text(&remove).contains(value));
    let list = command(&home)
        .args(["credentials", "list"])
        .output()
        .unwrap();
    assert!(list.status.success());
    assert_eq!(text(&list), "");
}

/// The first `add` chooses the store for good, so a session bus that is there
/// and fails chooses nothing (#791).
#[cfg(target_os = "linux")]
#[test]
fn a_session_bus_that_fails_does_not_choose_the_file_store() {
    use std::{io::Write, os::unix::net::UnixListener, process::Stdio};
    let home = TempDir::new().unwrap();
    let bus = home.path().join("failing-bus");
    let listener = UnixListener::bind(&bus).unwrap();
    // Hang up on each client before it can sign in.
    std::thread::spawn(move || listener.incoming().for_each(drop));
    let mut add = command(&home)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", bus.display()),
        )
        .args(["credentials", "add", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(add.stdin.take().unwrap(), "synthetic").unwrap();
    let output = add.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(
        text(&output),
        "verona credentials: the OS keychain reported a platform failure\n"
    );
    let store = home.path().join("data/credentials");
    assert_eq!(std::fs::read_dir(store).unwrap().count(), 0);
}

#[test]
fn an_invalid_credential_name_is_a_usage_error_before_any_storage_is_touched() {
    let home = TempDir::new().unwrap();
    let rule = "use a credential name of 1–120 ASCII letters, digits, dots, underscores or \
                hyphens, starting with a letter or digit";
    for args in [
        &["credentials", "add", "openai/compat"][..],
        &["credentials", "remove", ".hidden"],
        &[
            "credentials",
            "login",
            "two words",
            "--client-id",
            "client",
            "--token-url",
            "https://auth.example.test/token",
            "--device-url",
            "https://auth.example.test/device",
        ],
    ] {
        let output = command(&home).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {}", text(&output));
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(rule), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("'{}'", args[2])),
            "{args:?}: {stderr}"
        );
    }
    assert!(!home.path().join("data").exists());
}
