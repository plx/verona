//! Command exit status and output streams through the real binary (#643).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

use std::process::{Command, Output};

fn invoke(args: &[&str], code: i32) -> Output {
    let home = tempfile::tempdir().expect("isolated CLI home");
    let output = Command::new(env!("CARGO_BIN_EXE_verona"))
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
    let output = Command::new(env!("CARGO_BIN_EXE_verona"))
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
