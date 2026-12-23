//! A checkout's files cannot control the terminal that shows them (#1254, #1262).

use std::process::Command;

use serde_json::{Value, json};
use verona_types::escape::Escaped;

use super::{Project, hostile};

/// What a crafted key or value holds, and how text output shows it. ESC and
/// U+009B each start a control sequence, U+202E reverses the text after it,
/// and é is an ordinary letter.
const HOSTILE: &str = "é\u{1b}[2J\u{9b}2J\u{202e}é";
const SHOWN: &str = r"é\u001B[2J\u009B2J\u202Eé";

/// `HOSTILE` inside a TOML basic string or a JSON string. Only ESC needs an
/// escape in a file.
const WRITTEN: &str = "é\\u001b[2J\u{9b}2J\u{202e}é";

/// Runs the command and checks that no character on standard output or
/// standard error can control a terminal. Returns both.
fn printed(command: &mut Command, status: i32) -> (String, String) {
    let out = command.output().expect("execute CLI");
    assert_eq!(out.status.code(), Some(status), "{out:?}");
    (hostile::printed(out.stdout), hostile::printed(out.stderr))
}

fn printed_json(command: &mut Command, status: i32) -> Value {
    let (stdout, _) = printed(command.arg("--json"), status);
    serde_json::from_str(&stdout).expect("one JSON result")
}

fn project(config: &str) -> Project {
    let project = Project::new();
    project.write("work/.verona/config.toml", config);
    project
}

#[test]
fn an_error_about_a_checkout_file_shows_control_characters_as_escapes() {
    let unknown = format!(
        ":2:1 (project layer): key `editing.\"{SHOWN}\"`: \
         unknown field `{SHOWN}`, expected `default` or `families`"
    );
    // `verona-roles` builds this message, and the CLI escapes it.
    let fallback = format!(
        ":2:1 (project layer): key `roles.\"{SHOWN}\".fallback`: \
         role `{SHOWN}` falls back to a role that is not defined"
    );
    for (text, expected) in [
        (format!("[editing]\n\"{WRITTEN}\" = 1\n"), unknown),
        (
            format!("[roles.\"{WRITTEN}\"]\nfallback = \"none\"\n"),
            fallback,
        ),
    ] {
        let project = project(&text);
        let mut run = project.command("run");
        // The run stops before it can send a request to this address.
        run.env("ANTHROPIC_API_KEY", "fixture")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .arg("Hello");
        for mut command in [project.run(&["validate"]), run] {
            let (stdout, stderr) = printed(&mut command, 1);
            assert_eq!(stdout, "");
            assert!(stderr.trim_end().ends_with(&expected), "{stderr}");
        }
        let report = printed_json(&mut project.run(&["validate"]), 1);
        assert_eq!(report["valid"], false);
        let error = report["error"].as_str().unwrap();
        assert!(
            Escaped::line(error).to_string().ends_with(&expected),
            "{error}"
        );
    }
}

#[test]
fn a_key_in_a_checkout_file_cannot_add_a_line_to_an_error() {
    let project = project("[editing]\n\"x\\nConfiguration is valid.\\n\" = 1\n");
    let (_, stderr) = printed(&mut project.run(&["validate"]), 1);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.contains(r"unknown field `x\nConfiguration is valid.\n`"),
        "{stderr}"
    );
}

/// Each error comes from another crate, or from a parser that it calls, and
/// quotes a name or a value.
#[test]
fn a_name_in_a_checkout_file_cannot_add_a_line_to_an_error_from_another_crate() {
    let shown = hostile::SHOWN;
    let rule = "rule 0 of the project rules";
    let glob = format!("{rule} has an invalid glob `[{shown}`: error parsing glob '[{shown}': ");
    for (settings, expected) in [
        (
            "[roles.NAME]\nfallback = 'none'",
            format!("role `{shown}` falls back to a role that is not defined"),
        ),
        (
            "[roles.NAME]\nfallback = NAME",
            format!("role fallbacks form a cycle: {shown} -> {shown}"),
        ),
        (
            "[[permissions.rules]]\neffect = 'deny'\ntool = NAME",
            format!("{rule}: unknown variant `{shown}`, expected `name` or `glob`"),
        ),
        (
            "[[permissions.rules]]\neffect = 'deny'\ntool = { name = 'read' }\nNAME = 1",
            format!("{rule}: unknown field `{shown}`"),
        ),
        (
            "[[permissions.rules]]\neffect = 'deny'\ntool = { glob = GLOB }",
            glob,
        ),
        (
            "[[permissions.rules]]\neffect = 'deny'\ntool = { name = 'read' }\n\
             args = [{ path = { anchor = 'absolute', glob = NAME } }]",
            format!("{rule} has an absolute path pattern `{shown}` that is not absolute"),
        ),
        (
            "[mcp.servers.NAME]\ncommand = 'x'",
            format!("invalid MCP server {shown}: invalid tool name `{shown}`: "),
        ),
        (
            "[mcp.servers.NAME]\nargs = []",
            format!("a transport override for {shown} requires"),
        ),
    ] {
        // A JSON string is a TOML basic string, with the line break escaped.
        let settings = settings
            .replace("NAME", &json!(hostile::NAME).to_string())
            .replace("GLOB", &json!(format!("[{}", hostile::NAME)).to_string());
        let project = project(&settings);
        project.trust();
        let mut run = project.command("run");
        run.env("ANTHROPIC_API_KEY", "fixture")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .arg("Hello");
        let mut commands = vec![project.run(&["validate"])];
        // A run compiles the globs only once the model calls a tool.
        if !settings.contains("glob") {
            commands.push(run);
        }
        for mut command in commands {
            let (_, stderr) = printed(&mut command, 1);
            assert_eq!(stderr.lines().count(), 1, "{stderr}");
            assert!(stderr.contains(&expected), "{expected}\n{stderr}");
        }
        let report = printed_json(&mut project.run(&["validate"]), 1);
        assert!(report["error"].as_str().unwrap().contains(&expected));
    }
}

/// Only a session start selects a model, so `validate` accepts these files.
#[test]
fn a_name_in_a_checkout_file_cannot_add_a_line_to_the_error_of_a_model_choice() {
    let shown = hostile::SHOWN;
    for (args, settings, expected) in [
        (
            &["--role", "main"][..],
            "[providers.anthropic.roles.main]\nmodel = NAME",
            format!("fallbacks: anthropic: {shown} is not in the catalog"),
        ),
        (
            &["--model", "unknown"],
            "[providers.priority]\nglobal = [NAME]",
            format!("no provider can serve `unknown` for role `main`: {shown}: "),
        ),
        (
            &["--role", hostile::NAME],
            "[roles.NAME]\n[providers.priority]\nglobal = [NAME]",
            format!("no provider can serve role `{shown}` or its fallbacks: {shown}: "),
        ),
        (
            &["--role", hostile::NAME],
            "[roles.NAME]\n[providers.priority]\nglobal = []",
            format!("no provider in priority order for role {shown}"),
        ),
    ] {
        let project = project(&settings.replace("NAME", &json!(hostile::NAME).to_string()));
        let mut run = project.command("run");
        run.env("ANTHROPIC_API_KEY", "fixture")
            .args(args)
            .arg("Hello");
        let (_, stderr) = printed(&mut run, 1);
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.contains(&expected), "{expected}\n{stderr}");
    }
}

#[test]
fn a_warning_about_a_checkout_file_shows_control_characters_as_escapes() {
    let project = project(&format!("\"{WRITTEN}\" = 1\n\"plain é\" = 1\n"));
    let key = format!("unknown configuration key `\"{SHOWN}\"`");
    let (stdout, _) = printed(&mut project.run(&["validate"]), 0);
    assert!(stdout.contains(&key), "{stdout}");
    assert!(stdout.contains("key `\"plain é\"`"), "{stdout}");
    let report = printed_json(&mut project.run(&["validate"]), 0);
    let warnings = report["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().unwrap().ends_with(&key)));
}

#[test]
fn a_hook_name_in_a_trusted_checkout_cannot_add_a_line_to_a_warning() {
    let project = project(&format!(
        "[[hooks.handlers]]\nname = \"{WRITTEN}\\nConfiguration is valid.\"\n\
         point = \"session_end\"\ntype = \"command\"\ncommand = \"/bin/true\"\n\
         timeout_secs = 5\n"
    ));
    project.trust();
    let shown = format!(r"`{SHOWN}\nConfiguration is valid.`.");
    for (mut command, status) in [
        (project.run(&["validate"]), 0),
        (project.command("doctor"), 1),
    ] {
        let (stdout, _) = printed(&mut command, status);
        let warning = stdout.lines().find(|line| line.contains("session_end"));
        assert!(warning.unwrap().ends_with(&shown), "{stdout}");
    }
}

#[test]
fn shown_configuration_escapes_control_characters_and_keeps_every_value() {
    // Without ESC, the TOML writer picks a literal string for a value with a
    // quote or a backslash, and a multi-line one for a value with a line
    // break. Neither has escapes.
    let path = "C:\\new\u{9b}2J\u{202e}\"é";
    let lines = "one\n\t'two' \"\u{9b}2J\u{202e}é\"\\\n";
    let expected = json!({HOSTILE: HOSTILE, "path": path, "lines": [lines], "plain": "é\\"});
    let table: toml::Table = [("custom", toml::Value::try_from(&expected).unwrap())]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    let project = project(&toml::to_string(&table).unwrap());

    let (stdout, _) = printed(&mut project.run(&["show"]), 0);
    let shown: toml::Table = stdout.parse().expect("TOML");
    assert_eq!(shown["custom"], table["custom"]);
    assert!(
        stdout.contains(&format!("\"{SHOWN}\" = \"{SHOWN}\"\n")),
        "{stdout}"
    );
    assert!(stdout.contains("plain = 'é\\'\n"), "{stdout}");
    let shown = printed_json(&mut project.run(&["show"]), 0);
    assert_eq!(shown["custom"], expected);

    let key = format!("custom.\"{SHOWN}\"");
    let (stdout, _) = printed(&mut project.run(&["explain", "custom"]), 0);
    assert!(
        stdout.contains(&format!("{key} = \"{SHOWN}\"\n")),
        "{stdout}"
    );
    let shown = r#"custom.path = "C:\\new\u009B2J\u202E\"é""#;
    assert!(stdout.contains(&format!("{shown}\n")), "{stdout}");
    assert!(stdout.contains("custom.plain = 'é\\'\n"), "{stdout}");
    let explained = printed_json(&mut project.run(&["explain", "custom"]), 0);
    let values = explained["values"].as_array().unwrap();
    let value = values.iter().find(|value| value["key"] == key).unwrap();
    assert_eq!(value["value"], HOSTILE);
    // The key that `explain` prints selects the same setting.
    let explained = printed_json(&mut project.run(&["explain", &key]), 0);
    assert_eq!(explained["values"][0]["value"], HOSTILE);
}

#[test]
fn doctor_shows_control_characters_in_checkout_files_as_escapes() {
    let project = project(&format!("\"{WRITTEN}\" = 1\n"));
    // `verona-mcp` passes this name on, and the line break is part of it.
    project.write(
        "work/.mcp.json",
        &json!({"mcpServers": {format!("{HOSTILE}\n[ok] config: x"): {"command": "x"}}})
            .to_string(),
    );
    // This provider name comes from the user's file, and the fix repeats it.
    project.write(
        "home/config/config.toml",
        &format!("[credentials.\"{WRITTEN}\"]\nenv = [\"UNSET_KEY\"]\n"),
    );
    let doctor = || {
        let mut command = project.command("doctor");
        command.env("ANTHROPIC_API_KEY", "fixture");
        command
    };
    let (stdout, _) = printed(&mut doctor(), 1);
    assert!(
        stdout.contains(&format!("Unknown configuration key \"{SHOWN}\".\n")),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("] server.{SHOWN}\\n[ok] config: x: ")),
        "{stdout}"
    );
    assert!(!stdout.contains("\n[ok] config: x"), "{stdout}");
    assert!(
        stdout.contains(&format!("helper in credentials.{SHOWN}.\n")),
        "{stdout}"
    );
    let report = printed_json(&mut doctor(), 1);
    let names: Vec<_> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|check| check["name"].as_str())
        .collect();
    let server = format!("server.{HOSTILE}\n[ok] config: x");
    assert!(names.contains(&server.as_str()), "{names:?}");
}
