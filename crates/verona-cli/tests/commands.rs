//! The headless client lists and invokes built-in, native and Claude commands (#237).

#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

use serde_json::Value;
use std::{fs, process::Command};
use tempfile::tempdir;

#[test]
fn client_lists_each_source_and_invokes_the_same_registered_definition() {
    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    let native = repo.join(".verona/commands");
    let claude = repo.join(".claude/commands");
    let nested = repo.join("src/nested");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&native).unwrap();
    fs::create_dir_all(&claude).unwrap();
    fs::write(
        native.join("review.md"),
        "---\ndescription: Native review\nargument_hint: BRANCH\n---\nReview {{ args[0] }}.",
    )
    .unwrap();
    fs::write(claude.join("review.md"), "Lower precedence.").unwrap();
    fs::write(claude.join("greet.md"), "Greet $0.").unwrap();
    let cli = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_verona"))
            .current_dir(&nested)
            .env("VERONA_HOME", dir.path().join("verona"))
            .env("HOME", dir.path().join("home"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .args(["commands", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let list = cli(&["list"]);
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["greet", "help", "review"]
    );
    assert_eq!(list[0]["source"]["origin"], "project");
    assert_eq!(list[1]["source"]["type"], "builtin");
    assert_eq!(
        list[2]["source"]["path"],
        native.join("review.md").to_str().unwrap()
    );
    assert_eq!(
        list[2]["shadowed"][0]["path"],
        claude.join("review.md").to_str().unwrap()
    );
    let help = cli(&["invoke", "/help"]);
    assert_eq!(help["commands"], list);
    let template = cli(&["invoke", "/review", "testing"]);
    assert_eq!(template["goal"], "Review testing.");
    assert_eq!(template["type"], "template");
    let imported = cli(&["invoke", "greet", "Taylor"]);
    assert_eq!(imported["goal"], "Greet Taylor.");
    assert_eq!(
        cli(&["-c", "instructions.sources.claude=false", "list"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn an_invalid_command_name_is_a_usage_error() {
    let dir = tempdir().unwrap();
    let rule = "use a command name that is not empty and has no '/', '\\' or whitespace";
    for args in [
        &["commands", "invoke", "//review"][..],
        &["commands", "invoke", "two words"],
        &["run", "--command", "/"],
        &["run", "--command", "a/b"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_verona"))
            .current_dir(dir.path())
            .env("VERONA_HOME", dir.path().join("verona"))
            .env("HOME", dir.path().join("home"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(rule), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("'{}'", args[2])),
            "{args:?}: {stderr}"
        );
    }
}
