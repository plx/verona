//! Command exit status and output streams through the real binary (#643, #1479, #1489, #1498).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

use std::process::{Command, Output};

fn invoke(args: &[&str], code: i32) -> Output {
    let home = tempfile::tempdir().expect("isolated CLI home");
    let output = Command::new(verona_testkit::binary_path!("verona"))
        .env_clear()
        .env("VERONA_HOME", home.path())
        .current_dir(home.path())
        .args(args)
        .output()
        .expect("run verona");
    assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
    assert_eq!(
        home.path()
            .read_dir()
            .expect("inspect isolated home")
            .count(),
        0,
        "{args:?}"
    );
    output
}

#[test]
fn sessions_exposes_its_commands() {
    let output = invoke(&["sessions", "--help"], 0);
    assert_eq!(output.stderr, b"");
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["list", "show", "resume"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{help}"
        );
    }
}

#[test]
fn help_and_version_exit_success() {
    for args in [&["--help"][..], &["run", "--help"]] {
        let output = invoke(args, 0);
        assert_eq!(output.stderr, b"");
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("Usage: verona")
        );
    }
    let version = invoke(&["--version"], 0);
    assert_eq!(version.stderr, b"");
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("verona ", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn usage_errors_exit_usage() {
    for args in [
        &["frobnicate"][..],
        &["run", "--bogus"],
        &["config", "explain", "a b"],
    ] {
        let output = invoke(args, 2);
        assert_eq!(output.stdout, b"");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(args.last().unwrap()), "{args:?} {error}");
    }
    // The argument can hold a credential, so the error names only the flag.
    for text in ["novalue", " =x", "a b=x", r#""a=b""#] {
        let output = invoke(&["run", "-c", text], 2);
        assert_eq!(output.stdout, b"");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains("'--config <KEY=VALUE>': expected KEY=VALUE: "),
            "{text}: {error}"
        );
        assert!(!error.contains(text), "{text}: {error}");
    }
}

#[test]
fn a_failed_command_prints_each_cause_once() {
    // A directory stands in for an unreadable file: the tests may run as
    // root, which can read a file whatever its permissions (#739).
    let root = tempfile::tempdir().expect("isolated root");
    let project = root.path().join("project");
    std::fs::create_dir_all(project.join(".verona").join("config.toml"))
        .expect("configuration path as a directory");
    // The CLI names the file under the canonical working directory.
    let config = project
        .canonicalize()
        .expect("canonical project")
        .join(".verona")
        .join("config.toml");
    let cause = std::fs::read_to_string(&config)
        .expect_err("a directory does not read as text")
        .to_string();
    let output = Command::new(verona_testkit::binary_path!("verona"))
        .env_clear()
        .env("HOME", root.path())
        .env("VERONA_HOME", root.path().join("home"))
        .arg("models")
        .arg("-C")
        .arg(&project)
        .arg("roles")
        .output()
        .expect("run verona");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.starts_with(&format!(
            "verona models: could not read {}: ",
            config.display()
        )),
        "{error}"
    );
    assert_eq!(error.matches(&cause).count(), 1, "{cause:?} in {error}");
}

/// An invalid traces endpoint is a usage error before any configuration,
/// credential or MCP work. The message names the flag and the rule but never
/// the value, which can carry a password.
#[test]
fn invalid_otel_traces_endpoint_exits_usage_without_echoing_it() {
    let userinfo = "https://user:secret@collector.example/v1/traces";
    for args in [
        &["serve", "--otel-traces-endpoint", "not-a-url"][..],
        &["run", "--otel-traces-endpoint", "not-a-url", "hi"],
        &["run", "--otel-traces-endpoint", userinfo, "hi"],
    ] {
        let output = invoke(args, 2);
        assert_eq!(output.stdout, b"", "{args:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("--otel-traces-endpoint"), "{args:?} {error}");
        assert!(
            error.contains("expected an HTTP(S) traces endpoint"),
            "{args:?} {error}"
        );
        assert!(!error.contains(args[2]), "{args:?} {error}");
        assert!(!error.contains("secret"), "{args:?} {error}");
    }
}

#[cfg(unix)]
#[path = "fixtures/closed_output.rs"]
mod closed_output;

/// Commands with nobody at the other end of an output (#1479).
#[cfg(unix)]
mod closed {
    use std::{
        fs,
        path::PathBuf,
        process::{Command, Output, Stdio},
    };

    use super::closed_output::{cause, closed};

    struct Fixture {
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temporary directory");
            let root = dir.path().to_path_buf();
            // The name of this command has a space, so `commands` reports it.
            let commands = root.join("project/.verona/commands");
            fs::create_dir_all(&commands).expect("project commands");
            fs::write(commands.join("a b.md"), "Goal").expect("refused command");
            // Reading a directory fails, also for root.
            fs::create_dir_all(root.join("broken/.verona/config.toml")).expect("broken project");
            let hooks =
                include_str!("../../verona-testkit/decision-import/fixtures/hooks-v1.jsonl");
            let hook = hooks.lines().next().expect("a hook event");
            fs::write(root.join("hook.json"), hook).expect("hook event");
            Self { root, _dir: dir }
        }

        fn command(&self, project: &str, args: &[&str]) -> Command {
            let mut command = Command::new(verona_testkit::binary_path!("verona"));
            command
                .env_clear()
                .env("HOME", self.root.join("user"))
                .env("VERONA_HOME", self.root.join("home"))
                .current_dir(self.root.join(project))
                .args(args)
                .stdin(Stdio::null());
            command
        }

        /// The outputs of the command with a standard error that somebody
        /// reads, and with one that nobody reads.
        fn both(&self, project: &str, args: &[&str]) -> [Output; 2] {
            [Stdio::piped(), closed()].map(|stderr| {
                let mut command = self.command(project, args);
                command.stderr(stderr).output().expect("run verona")
            })
        }
    }

    #[test]
    fn a_command_keeps_its_exit_code_and_output_if_nobody_reads_standard_error() {
        let fixture = Fixture::new();
        for (project, args, code) in [
            // These two succeed and say something beside their answer.
            ("project", &["models", "list"][..], 0),
            ("project", &["commands", "list"], 0),
            // These fail with an error.
            ("broken", &["models", "roles"], 1),
            ("broken", &["run", "-o", "json", "Hello?"], 1),
            // This asks a question.
            ("project", &["trust"], 1),
            ("project", &["run", "--bogus"], 2),
        ] {
            let [read, unread] = fixture.both(project, args);
            assert_eq!(read.status.code(), Some(code), "{args:?}: {read:?}");
            assert_ne!(read.stderr, b"", "{args:?}");
            assert_eq!(unread.status.code(), Some(code), "{args:?}: {unread:?}");
            assert_eq!(unread.stdout, read.stdout, "{args:?}");
        }
        // The question that nobody saw has no answer.
        let [status, _] = fixture.both("project", &["trust", "--status"]);
        let status = String::from_utf8(status.stdout).unwrap();
        assert!(
            status.ends_with("is untrusted (no decision).\n"),
            "{status}"
        );
    }

    #[test]
    fn an_export_fails_without_a_panic_if_its_report_is_lost() {
        let fixture = Fixture::new();
        let file = fixture.root.join("hooks.jsonl");
        let file = file.to_str().expect("UTF-8 path");
        let hook = fs::File::open(fixture.root.join("hook.json")).expect("hook event");
        let capture = ["decision-import", "capture", "--claude-version", "2.1.331"];
        let captured = fixture
            .command("project", &capture)
            .args(["--file", file])
            .stdin(hook)
            .status()
            .expect("run verona");
        assert!(captured.success());

        let export = ["decision-import", "export", "--file", file];
        let [read, unread] = fixture.both("project", &export);
        assert_eq!(read.status.code(), Some(0), "{read:?}");
        serde_json::from_slice::<serde_json::Value>(&read.stderr).expect("a report");
        assert_eq!(unread.status.code(), Some(1), "{unread:?}");
        assert_eq!(unread.stdout, read.stdout);
    }

    #[test]
    fn an_answer_that_nobody_reads_is_an_error_with_and_without_standard_error() {
        let fixture = Fixture::new();
        for stderr in [Stdio::piped(), closed()] {
            let output = fixture
                .command("project", &["doctor"])
                .stdout(closed())
                .stderr(stderr)
                .output()
                .expect("run verona");
            assert_eq!(output.status.code(), Some(1), "{output:?}");
        }
    }

    #[test]
    fn trust_says_whether_it_saved_a_decision_that_it_cannot_show() {
        let fixture = Fixture::new();
        let run = |args: &[&str], answer: &str, stdout: Stdio| {
            let file = fixture.root.join("answer");
            fs::write(&file, answer).expect("answer");
            fixture
                .command("project", args)
                .stdin(fs::File::open(file).expect("answer"))
                .stdout(stdout)
                .output()
                .expect("run verona")
        };
        let cause = cause();
        let saved = "saved the trust decision, but could not show it: ";
        for (args, answer, message, status) in [
            (
                &["trust", "--status"][..],
                "",
                "",
                "untrusted (no decision)",
            ),
            (&["trust", "--yes"], "", saved, "trusted"),
            (&["trust", "--status"], "", "", "trusted"),
            (&["trust", "--revoke"], "", saved, "declined"),
            (&["trust"], "yes\n", saved, "trusted"),
        ] {
            let output = run(args, answer, closed());
            assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
            let error = String::from_utf8(output.stderr).unwrap();
            // The question comes first, on the same line as the error.
            let expected = format!("verona trust: {message}{cause}\n");
            assert!(error.ends_with(&expected), "{args:?}: {error}");

            let shown = run(&["trust", "--status"], "", Stdio::piped());
            let shown = String::from_utf8(shown.stdout).unwrap();
            assert!(
                shown.ends_with(&format!("\" is {status}.\n")),
                "{args:?}: {shown}"
            );
        }
    }

    /// The message of a command that had made `change` when it could not show
    /// its answer.
    fn unshown(output: &Output, change: &str, answer: &str) {
        assert_eq!(output.status.code(), Some(1), "{change}: {output:?}");
        let error = String::from_utf8(output.stderr.clone()).unwrap();
        let expected = format!(": {change}, but could not show {answer}: {}\n", cause());
        assert!(error.ends_with(&expected), "{change}: {error}");
    }

    // Only the store of a headless Linux host is a file in the test's directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn credentials_says_what_it_changed_when_it_cannot_show_its_answer() {
        let fixture = Fixture::new();
        let key = "a-synthetic-test-credential";
        let file = fixture.root.join("key");
        fs::write(&file, key).expect("synthetic key");
        let bus = format!("unix:path={}", fixture.root.join("absent-bus").display());
        let run = |action: &[&str], stdout: Stdio| {
            let output = fixture
                .command("project", &["credentials"])
                .args(action)
                .env("DBUS_SESSION_BUS_ADDRESS", &bus)
                .stdin(fs::File::open(&file).expect("synthetic key"))
                .stdout(stdout)
                .output()
                .expect("run verona");
            assert!(!format!("{output:?}").contains(key), "{action:?}");
            output
        };
        for (action, change, stored) in [
            ("add", "saved the credential", "fixture\n"),
            ("remove", "removed the credential", ""),
        ] {
            unshown(&run(&[action, "fixture"], closed()), change, "the answer");
            let list = run(&["list"], Stdio::piped());
            assert_eq!(String::from_utf8(list.stdout).unwrap(), stored, "{action}");
        }
        // Nothing was removed this time.
        let error = run(&["remove", "fixture"], closed()).stderr;
        let error = String::from_utf8(error).unwrap();
        assert_eq!(error, "verona credentials: credential was not found\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refresh_says_whether_it_saved_a_catalog_that_it_cannot_show() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let fixture = Fixture::new();
        let server = MockServer::start().await;
        let feed = serde_json::json!({"demo":{"models":{"new-model":{
            "limit":{"context":9000,"output":500},"cost":{"input":3,"output":7}
        }}}});
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed))
            .expect(2)
            .mount(&server)
            .await;
        let source = server.uri();
        let refresh = ["models", "refresh", "--source", &source];
        let run = |args: &[&str]| {
            let mut command = fixture.command("project", &refresh);
            let command = command.args(args).stdout(closed());
            command.output().expect("run verona")
        };
        for args in [&[][..], &["--json"]] {
            unshown(&run(args), "saved the model catalog", "the answer");
        }
        let list = fixture.command("project", &["models", "list"]).output();
        let list = String::from_utf8(list.expect("run verona").stdout).unwrap();
        assert!(list.starts_with("demo/new-model "), "{list}");

        // The saved catalog is fresh, so this refresh saves nothing.
        let fresh = run(&["--if-older-than", "86400"]);
        assert_eq!(fresh.status.code(), Some(1), "{fresh:?}");
        let error = String::from_utf8(fresh.stderr).unwrap();
        assert_eq!(error, format!("verona models: {}\n", cause()));
    }

    #[test]
    fn an_evaluation_says_whether_it_logged_results_that_it_cannot_show() {
        let fixture = Fixture::new();
        let evaluation =
            verona_testkit::package_path!("../verona-testkit/tests/decision-evaluation");
        let [corpus, plan] =
            ["seed-v1.json", "smoke-plan.json"].map(|file| format!("{evaluation}/{file}"));
        let run = |mode: &str| {
            let mut command = fixture.command("project", &["decision-eval", mode]);
            command.args(["--corpus", &corpus, "--plan", &plan, "--log", "run.jsonl"]);
            command.stdout(closed()).output().expect("run verona")
        };
        let log = || fs::read_to_string(fixture.root.join("project/run.jsonl")).expect("log");
        unshown(
            &run("scripted"),
            "saved the results in the log",
            "the report",
        );
        let saved = log();
        assert!(saved.contains(r#""record":"observed""#), "{saved}");

        // Every result is in the log now, so neither command adds one.
        for mode in ["scripted", "replay"] {
            let output = run(mode);
            assert_eq!(output.status.code(), Some(1), "{mode}: {output:?}");
            let error = String::from_utf8(output.stderr).unwrap();
            assert_eq!(error, format!("verona decision-eval: {}\n", cause()));
            assert_eq!(log(), saved, "{mode}");
        }
    }
}
