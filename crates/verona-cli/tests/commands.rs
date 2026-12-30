//! The headless client lists and invokes built-in, native and Claude commands (#237).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

use serde_json::Value;
use std::{fs, process::Command};
use tempfile::tempdir;

#[cfg(unix)]
#[path = "fixtures/hostile.rs"]
mod hostile;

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
        let result = Command::new(verona_testkit::binary_path!("verona"))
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
    let rule = "use a command name that is not empty and has no '/', '\\', whitespace or \
                control characters";
    for args in [
        &["commands", "invoke", "//review"][..],
        &["commands", "invoke", "two words"],
        &["run", "--command", "/"],
        &["run", "--command", "a/b"],
    ] {
        let output = Command::new(verona_testkit::binary_path!("verona"))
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

/// Only Unix file systems take these file names.
#[cfg(unix)]
#[test]
fn a_command_file_cannot_control_the_terminal_that_lists_or_invokes_it() {
    use hostile::{NAME, SHOWN, printed};
    use verona_types::escape::Escaped;

    let dir = tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    let native = repo.join(".verona/commands");
    let claude = repo.join(".claude/commands");
    for path in [&repo.join(".git"), &native, &claude] {
        fs::create_dir_all(path).unwrap();
    }
    let quoted = Escaped::line(serde_json::json!(NAME));
    let goal = format!("Tell {NAME}\r\n\tthe news.");
    let body = format!("---\ndescription: {quoted}\nargument_hint: {quoted}\n---\n{goal}");
    // A direction override is no control character, so it may be in a name.
    fs::write(native.join("news\u{202e}.md"), &body).unwrap();
    // These names follow the rule for MCP prompts, so the files are not listed.
    for refused in ["escape\u{1b}[2J", "escape\u{9b}2J", NAME] {
        fs::write(native.join(format!("{refused}.md")), &body).unwrap();
    }
    fs::write(native.join("yaml.md"), "---\ndescription: [x\n---\nGoal").unwrap();
    let field = format!("---\n{quoted}: 1\n---\nGoal");
    fs::write(claude.join("field.md"), field).unwrap();
    let cli = |args: &[&str]| {
        let result = Command::new(verona_testkit::binary_path!("verona"))
            .current_dir(&repo)
            .env("VERONA_HOME", dir.path().join("verona"))
            .env("HOME", dir.path().join("home"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .arg("commands")
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        (result.stdout, printed(result.stderr))
    };

    let (stdout, stderr) = cli(&["list"]);
    let native = native.display();
    let row = format!(r"/news\u202E {SHOWN} — {SHOWN} ({native}/news\u202E.md)");
    let built_in = "/help — List available slash commands. (built-in)";
    let imported = format!("/field — Goal ({}/field.md)", claude.display());
    assert_eq!(printed(stdout), format!("{imported}\n{built_in}\n{row}\n"));
    for refused in [r"escape\u001B[2J", r"escape\u009B2J", SHOWN] {
        let problem = format!(
            "verona commands: {native}/{refused}.md: expected a non-empty command filename \
             without whitespace, control characters or path separators\n"
        );
        assert!(stderr.contains(&problem), "{stderr}");
    }
    // A parser's excerpt keeps its lines. They are indented, and so is a line
    // that starts in the quoted text.
    assert!(stderr.contains("\n  1 | description: [x\n"), "{stderr}");
    assert!(stderr.contains("\n  Forged line"), "{stderr}");
    for line in stderr.lines() {
        assert!(line.starts_with("verona commands: ") || line.starts_with("  "));
    }

    let (stdout, _) = cli(&["list", "--json"]);
    let list: Value = serde_json::from_str(&printed(stdout)).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 3, "{list}");
    assert_eq!(list[2]["name"], "news\u{202e}");
    assert_eq!(list[2]["description"], NAME);
    assert_eq!(list[2]["argument_hint"], NAME);
    let path = list[2]["source"]["path"].as_str().unwrap();
    assert!(path.ends_with("/news\u{202e}.md"), "{path}");

    // The template has lines of its own, so its line breaks stay, also `\r\n`.
    let (stdout, _) = cli(&["invoke", "news\u{202e}"]);
    assert_eq!(
        String::from_utf8(stdout).unwrap(),
        format!("Tell {}\r\n\tthe news.\n", Escaped::block(NAME))
    );
    let (stdout, _) = cli(&["invoke", "news\u{202e}", "--json"]);
    let invoked: Value = serde_json::from_str(&printed(stdout)).unwrap();
    assert_eq!(invoked["goal"], goal);
}

#[path = "commands/preview.rs"]
mod preview;
