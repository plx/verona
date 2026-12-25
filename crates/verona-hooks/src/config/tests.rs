//! Layer provenance, pre-registration validation and event selection (#284).

use std::fs;

use proptest::prelude::*;
use serde_json::{Value, json};
use verona_config::load::Loader;
use verona_content::block::ToolCallBlock;
use verona_model::{
    id::{IdGen, SequentialIdGen},
    operation::OperationState,
};
use verona_testkit::checkout::config_root;
use verona_tools::result::ToolResult;
use verona_types::error::ErrorChain;

use super::*;
use crate::{Event, command::CommandEvent};

fn native(name: &str) -> String {
    format!(
        r#"
        [[hooks.handlers]]
        type = "command"
        name = "{name}"
        point = "before_tool"
        command = "private-command"
        timeout_secs = 3
    "#
    )
}

fn put(root: &Path, name: &str, text: impl AsRef<[u8]>) {
    let file = root.join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic, so they are not mistaken for the error under test"
)]
fn discover(root: &Path, trust: bool) -> Result<Registry, HookSettingsError> {
    let mut config = Loader::new()
        .project_root(&config_root(root))
        .user_file(root.join("user.toml"))
        .personal_file(root.join("personal.toml"))
        .load()
        .unwrap();
    config.set_workspace_trusted(trust);
    load(
        &config,
        root,
        &config_root(root),
        true,
        Some(&root.join("user")),
    )
}

#[test]
fn http_urls_are_checked_during_hook_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let declaration = |url: &str| {
        put(
            root,
            "user.toml",
            format!(
                "[[hooks.handlers]]\nname='test'\ntype='http'\nurl='{url}'\npoint='before_tool'\ntimeout_secs=5\n"
            ),
        );
        discover(root, false)
    };
    assert!(declaration("http://example.invalid/hook?private=1").is_ok());
    for invalid in [
        "https://user:private@example.invalid/hook",
        "https://example.invalid/hook#private",
    ] {
        let error = declaration(invalid).unwrap_err().to_string();
        assert!(error.contains("hooks.handlers.url"), "{error}");
        assert!(error.contains("user.toml:"), "{error}");
        assert!(!error.contains("private"), "{error}");
    }
}

fn names<'a>(r: &'a Registry, event: &Event) -> Vec<&'a str> {
    r.for_event(event)
        .into_iter()
        .map(|(name, _)| name.as_str())
        .collect()
}

fn proposal(name: &str) -> Event {
    Event::BeforeTool {
        invocation_id: SequentialIdGen::default().next_id(),
        call: ToolCallBlock::new("id", name, json!({})),
    }
}

fn command() -> Value {
    json!({"type":"command","command":"private-command"})
}

fn commands(matcher: &str) -> Value {
    json!({"matcher":matcher, "hooks":[command()]})
}

#[test]
fn handler_names_keep_significant_whitespace_and_colons() {
    let dir = tempfile::tempdir().unwrap();
    let names_in_order = ["  終了:a:b ", "終了:a:b"];
    let config: String = names_in_order.iter().map(|name| native(name)).collect();
    put(dir.path(), "user.toml", config);
    let registry = discover(dir.path(), false).unwrap();
    assert_eq!(names(&registry, &proposal("probe")), names_in_order);
}

#[test]
fn personal_settings_do_not_require_trust_and_local_arrays_replace_them_only_after_grant() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    put(root, "user.toml", native("user"));
    put(root, ".verona/config.toml", native("project"));
    let event = proposal("probe");
    assert_eq!(names(&discover(root, false).unwrap(), &event), ["user"]);
    assert_eq!(names(&discover(root, true).unwrap(), &event), ["project"]);
    put(root, "personal.toml", native("personal"));
    put(root, ".verona/config.local.toml", native("local"));
    assert_eq!(names(&discover(root, false).unwrap(), &event), ["personal"]);
    let trusted = discover(root, true).unwrap();
    assert_eq!(names(&trusted, &event), ["local"]);
    assert!(!format!("{trusted:?}").contains("private-command"));
}

#[test]
fn untrusted_checkout_is_excluded_even_when_files_are_invalid_or_too_large() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for invalid in [
        native("duplicate").repeat(2),
        native(""),
        native("  \u{2003}"),
        native("tool").replace("before_tool", "scope_enter"),
        native("tool").replace("= 3", "= 0"),
        native("tool").replace("= 3", "= 3\nunrecognized = true"),
        native("tool").replace("private-command", " "),
    ] {
        put(root, ".verona/config.toml", invalid);
        assert!(discover(root, false).unwrap().is_empty());
        let error = discover(root, true).unwrap_err().to_string();
        assert!(!error.contains("private-command"));
    }
    put(root, ".verona/config.toml", "");
    for invalid in [b"{".to_vec(), vec![b' '; 1_048_577]] {
        put(root, ".claude/settings.json", invalid);
        assert!(discover(root, false).unwrap().is_empty());
        assert!(matches!(
            discover(root, true),
            Err(HookSettingsError::Claude {
                layer: "project",
                ..
            })
        ));
    }
}

#[test]
fn claude_groups_only_select_their_event_and_matching_verona_tool() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    put(
        root,
        ".claude/settings.json",
        json!({"hooks":{
            "PreToolUse":[commands("read, write | list"), commands("^list_.*$")],
            "PostToolUse":[commands("*")],
            "PostToolUseFailure":[commands("read")],
            "SessionEnd":[commands("other"), commands("logout")],
            "UnknownEvent":[commands("*")],
            "SessionStart":[{"hooks":[{"type":"agent"}]}]
        }})
        .to_string(),
    );
    let r = discover(root, true).unwrap();
    for tool in ["read", "write", "list"] {
        assert_eq!(
            names(&r, &proposal(tool)),
            ["claude.project.PreToolUse.0.0"]
        );
    }
    assert_eq!(
        names(&r, &proposal("list_dir")),
        ["claude.project.PreToolUse.1.0"]
    );
    assert_eq!(names(&r, &proposal("prefix_list_dir")), Vec::<&str>::new());
    assert_eq!(names(&r, &Event::SessionStart), Vec::<&str>::new());
    assert_eq!(
        names(&r, &Event::SessionEnd),
        ["claude.project.SessionEnd.0.0"]
    );
    for (state, error, name) in [
        (OperationState::Completed, false, "PostToolUse"),
        (OperationState::Completed, true, "PostToolUseFailure"),
        (OperationState::Failed, false, "PostToolUseFailure"),
    ] {
        let event = Event::AfterTool {
            invocation_id: SequentialIdGen::default().next_id(),
            operation_id: SequentialIdGen::default().next_id(),
            call: ToolCallBlock::new("id", "read", json!({})),
            state,
            result: Some(Box::new(ToolResult::text("result").with_error(error))),
        };
        assert_eq!(names(&r, &event), [format!("claude.project.{name}.0.0")]);
    }
}

#[test]
fn claude_sources_merge_deduplicate_and_obey_disable_all_without_disabling_verona() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    put(root, "user.toml", native("native"));
    let event = proposal("read");
    let settings = json!({"hooks":{"PreToolUse":[commands("read")]}}).to_string();
    put(root, "user/settings.json", &settings);
    put(root, ".claude/settings.json", &settings);
    let active = ["native", "claude.user.PreToolUse.0.0"];
    assert_eq!(names(&discover(root, true).unwrap(), &event), active);
    put(
        root,
        ".claude/settings.json",
        json!({"hooks":{"PreToolUse":[commands("read|write")]}}).to_string(),
    );
    let overlapping = discover(root, true).unwrap();
    assert_eq!(names(&overlapping, &event), active);
    assert_eq!(
        names(&overlapping, &proposal("write")),
        ["native", "claude.project.PreToolUse.0.0"]
    );
    put(
        root,
        ".claude/settings.local.json",
        r#"{"disableAllHooks":true}"#,
    );
    assert_eq!(names(&discover(root, true).unwrap(), &event), ["native"]);
    assert_eq!(names(&discover(root, false).unwrap(), &event), active);
}

#[test]
fn unsupported_conditions_and_invalid_selectors_never_become_unconditional() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let rejected = |group: &Value| {
        put(
            root,
            "user/settings.json",
            json!({"hooks":{"PreToolUse":[group]}}).to_string(),
        );
        let error = discover(root, false).unwrap_err().to_string();
        assert!(!error.contains("private-command"));
    };
    rejected(&commands("["));
    for (field, value) in [
        ("if", json!("read(path)")),
        ("async", json!(true)),
        ("asyncRewake", json!(true)),
        ("shell", json!("powershell")),
        ("timeout", json!(-3)),
        ("timeout", json!(0)),
    ] {
        let mut group = commands("*");
        group["hooks"][0][field] = value;
        rejected(&group);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn configured_command_failure_policy_preserves_explicit_refusals_and_exit_handling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let event = proposal("write");
    for (code, policy, blocks) in [
        (1, "block", true),
        (1, "continue", false),
        (2, "continue", true),
    ] {
        let mut group = commands("*");
        group["hooks"][0]["command"] = json!(format!("exit {code}"));
        group["hooks"][0]["onFailure"] = json!(policy);
        put(
            root,
            "user/settings.json",
            json!({"hooks":{"PreToolUse":[group]}}).to_string(),
        );
        let r = discover(root, false).unwrap();
        let (name, handler) = r.for_event(&event)[0];
        let result = handler
            .run(&crate::Request {
                handler: name.to_owned(),
                session_id: SequentialIdGen::default().next_id(),
                source: None,
                event: event.clone(),
            })
            .await;
        assert_eq!(result.is_err(), code == 1);
        let refused = match result {
            Ok(outcome) => matches!(outcome, crate::Outcome::Block { .. }),
            Err(_) => handler.failure_policy() == FailurePolicy::Block,
        };
        assert_eq!(refused, blocks);
    }
}

#[test]
fn http_settings_validate_policy_and_endpoints_without_network_or_echoing_the_url() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let definition = r#"
        [[hooks.handlers]]
        type = "http"
        name = "endpoint"
        point = "before_tool"
        url = "https://example.invalid/private"
        failure_policy = "continue"
        timeout_secs = 1
    "#;
    put(root, "user.toml", definition);
    let r = discover(root, false).unwrap();
    assert_eq!(
        r.for_event(&proposal("read"))[0].1.failure_policy(),
        FailurePolicy::Continue
    );
    assert!(!format!("{r:?}").contains("private"));
    for invalid in [
        definition.replace("before_tool", "scope_enter"),
        definition.replace("https:", "file:"),
        definition.replace("continue", "skip"),
    ] {
        put(root, "user.toml", invalid);
        let error = discover(root, true).unwrap_err().to_string();
        assert!(!error.contains("private"));
    }
}

#[test]
fn a_zero_timeout_is_refused_when_the_settings_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let handlers = [
        native("command"),
        r#"
        [[hooks.handlers]]
        type = "http"
        name = "endpoint"
        point = "before_tool"
        url = "https://example.invalid/private"
        timeout_secs = 1
        "#
        .to_owned(),
        r#"
        [[hooks.handlers]]
        type = "verify_until_green"
        name = "verify"
        command = "private-command"
        timeout_secs = 1
        "#
        .to_owned(),
    ];
    for handler in handlers {
        let handler = handler.replace("timeout_secs = 3", "timeout_secs = 1");
        put(root, "user.toml", &handler);
        assert!(discover(root, false).is_ok(), "{handler}");
        put(
            root,
            "user.toml",
            handler.replace("timeout_secs = 1", "timeout_secs = 0"),
        );
        let error = discover(root, false).unwrap_err().to_string();
        assert!(
            error.ends_with(
                " (user layer): key `hooks.handlers`: \
                 invalid value, expected a whole number of seconds, at least 1"
            ),
            "{error}"
        );
    }
}

/// Each error names the key and where it is set, says what was expected and
/// leaves out the settings' own values (#791).
#[test]
fn an_invalid_hook_setting_is_reported_with_its_key_location_and_expected_form() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("user.toml");
    let handler = native("tool");
    for (settings, key, problem) in [
        (
            "\nhooks.max_continuations = 'private-command'\n".to_owned(),
            "hooks.max_continuations",
            "invalid value, expected u32",
        ),
        (
            "\nhooks.handlers = 'private-command'\n".to_owned(),
            "hooks.handlers",
            "invalid value, expected a sequence",
        ),
        (
            handler.replace("= 3", "= 'private-command'"),
            "hooks.handlers",
            "invalid value, expected a whole number of seconds, at least 1",
        ),
        (
            handler.replace("before_tool", "private-command"),
            "hooks.handlers",
            "invalid value, expected one of `session_start`, ",
        ),
        (
            handler.replace("\"command\"", "\"private-command\""),
            "hooks.handlers",
            "invalid value, expected one of `command`, `http`, `verify_until_green`",
        ),
        (
            handler.replace("\"tool\"", "\" \""),
            "hooks.handlers",
            "invalid value, expected `hooks.handlers.name` to be nonblank text",
        ),
        (
            handler.replace("timeout_secs = 3", ""),
            "hooks.handlers",
            "missing field `timeout_secs`",
        ),
        (
            handler.replace("= 3", "= 3\nunrecognized = 'private-command'"),
            "hooks.handlers",
            "unknown field `unrecognized`, expected one of `name`, ",
        ),
    ] {
        put(root, "user.toml", &settings);
        let error = discover(root, false).unwrap_err();
        let text = error.to_string();
        // Every setting above starts on the file's second line.
        assert!(
            text.starts_with(&format!("{}:2:", file.display())),
            "{text}"
        );
        assert!(
            text.contains(&format!(" (user layer): key `{key}`: {problem}")),
            "{text}"
        );
        assert!(!format!("{text} {error:?}").contains("private"), "{text}");
    }
}

/// A handler that reads well but cannot be registered is named with the place
/// that sets it (#790).
#[test]
fn a_handler_that_cannot_be_registered_is_named_with_its_location() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let handler = native("tool");
    let timeout = |kind: &str| {
        format!(
            "\n[[hooks.handlers]]\ntype = '{kind}'\nname = 'tool'\ntimeout_secs = {}\n",
            i64::MAX
        )
    };
    for (settings, problem) in [
        (
            handler.repeat(2),
            "expected a unique handler name at this hook point",
        ),
        (
            handler.replace("before_tool", "scope_enter"),
            "scope events have no command protocol",
        ),
        (
            handler.replace("before_tool", "stop") + "failure_policy = 'block'\n",
            "failure_policy only applies to before_tool",
        ),
        (
            handler.replace("private-command", " "),
            "invalid hook command or arguments",
        ),
        (
            handler
                .replace("= 3", "= 3\nargs = ['private\\u0000']")
                .replace('\'', "\""),
            "invalid hook command or arguments",
        ),
        (
            timeout("command") + "point = 'stop'\ncommand = 'private-command'\n",
            "invalid command hook timeout",
        ),
        (
            timeout("verify_until_green") + "command = 'private-command'\n",
            "invalid verification timeout",
        ),
        (
            timeout("http") + "point = 'stop'\nurl = 'https://example.invalid/private'\n",
            "invalid HTTP hook timeout",
        ),
    ] {
        put(root, "user.toml", &settings);
        let error = discover(root, false).unwrap_err();
        let text = ErrorChain::new(&error).to_string();
        let file = root.join("user.toml").display().to_string();
        // Every setting above starts on the file's second line.
        assert!(text.starts_with(&format!("{file}:2:")), "{text}");
        assert!(
            text.ends_with(&format!(
                " (user layer): key `hooks.handlers`: cannot register handler `tool`: {problem}"
            )),
            "{text}"
        );
        // On macOS a temporary directory can be under `/private`.
        let debug = format!("{error:?}").replace(&file, "");
        assert!(!debug.contains("private"), "{debug}");
    }
}

#[test]
fn a_handler_from_an_override_is_named_without_the_argument() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = Loader::new()
        .flag(
            "hooks.handlers=[{type='command', name=\"a\\u001b[2J\", point='scope_enter', \
             command='private-command', timeout_secs=3}]",
        )
        .load()
        .unwrap();
    let error = load(&config, root, &config_root(root), false, None).unwrap_err();
    assert_eq!(
        error.to_string(),
        "command-line overrides (flags layer): key `hooks.handlers`: \
         cannot register handler `a\\u001B[2J`"
    );
    assert!(!format!("{error:?}").contains("private"), "{error:?}");
}

/// Writes the user's Claude settings and returns why they cannot be imported.
fn rejected(root: &Path, settings: impl AsRef<[u8]>) -> ClaudeSettingsError {
    put(root, "user/settings.json", settings);
    let error = discover(root, false).unwrap_err();
    let file = root.join("user/settings.json").display().to_string();
    assert_eq!(
        error.to_string(),
        format!("cannot import user Claude hooks from {file}")
    );
    // On macOS a temporary directory can be under `/private`.
    let text = format!("{} {error:?}", ErrorChain::new(&error)).replace(&file, "");
    assert!(!text.contains("private"), "{text}");
    match error {
        HookSettingsError::Claude { source, .. } => source,
        other => panic!("expected a Claude settings error, got {other:?}"),
    }
}

#[test]
fn a_claude_group_with_an_unknown_field_is_named_by_event_and_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut group = commands("*");
    group["if"] = json!("private-condition");
    let settings = json!({"hooks":{"PreToolUse":[commands("*"), group]}});
    let error = rejected(dir.path(), settings.to_string());
    assert!(
        matches!(
            error,
            ClaudeSettingsError::Group {
                event: CommandEvent::PreToolUse,
                group: 1,
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "`hooks.PreToolUse[1]`: expected a `hooks` array, \
         an optional `matcher` string and no other field"
    );

    let error = rejected(dir.path(), r#"{"hooks":{"Stop":"private"}}"#);
    assert_eq!(
        error.to_string(),
        "`hooks.Stop`: expected an array of groups"
    );
}

#[test]
fn an_unreadable_claude_settings_path_keeps_the_kind_of_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("user/settings.json");
    fs::create_dir_all(&path).unwrap();
    // Whether opening or reading a directory fails depends on the platform.
    let expected = fs::read(&path).unwrap_err().kind();
    let error = discover(root, false).unwrap_err();
    let HookSettingsError::Claude {
        layer: "user",
        source: ClaudeSettingsError::Open(cause) | ClaudeSettingsError::Read(cause),
        ..
    } = &error
    else {
        panic!("expected an I/O error, got {error:?}");
    };
    assert_eq!(cause.kind(), expected);
    assert!(
        ErrorChain::new(&error)
            .to_string()
            .ends_with(&cause.to_string())
    );
}

#[test]
fn invalid_claude_settings_json_is_reported_by_position_without_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (settings, expected) in [
        ("{\n  \"private\" 1}", "invalid syntax at line 2 column 13"),
        ("{\"private\":", "unexpected end at line 1 column 11"),
        (
            "{\"hooks\":{},\n\"disableAllHooks\":\"private\"}",
            "unexpected value at line 2 column 27",
        ),
    ] {
        let error = rejected(root, settings);
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!("invalid settings JSON: {expected}")
        );
    }
    let error = rejected(root, vec![b' '; 1_048_577]);
    assert_eq!(error.to_string(), "settings exceed 1 MiB");
}

#[test]
fn an_invalid_claude_hook_is_named_by_event_group_and_hook() {
    let dir = tempfile::tempdir().unwrap();
    let with = |field: &str, value: Value| {
        let mut hook = command();
        hook[field] = value;
        hook
    };
    for (event, matcher, hook, problem) in [
        (
            "Stop",
            "",
            json!({"command":"private"}),
            "missing hook type",
        ),
        ("PreToolUse", "private[", command(), "invalid hook matcher"),
        (
            "PreToolUse",
            "",
            with("if", json!("read(private)")),
            "invalid command or unsupported condition or option",
        ),
        (
            "PreToolUse",
            "",
            with("async", json!(true)),
            "background command hooks are unsupported",
        ),
        (
            "PreToolUse",
            "",
            with("shell", json!("private-shell")),
            "unsupported command shell",
        ),
        (
            "Stop",
            "",
            with("command", json!(" ")),
            "invalid hook command or arguments",
        ),
        (
            "Stop",
            "",
            with("timeout", json!(0)),
            "invalid command hook timeout",
        ),
        (
            "Stop",
            "",
            with("onFailure", json!("block")),
            "onFailure block requires a PreToolUse hook",
        ),
    ] {
        let group =
            json!({"matcher": matcher, "hooks": [{"type":"prompt"}, {"type":"agent"}, hook]});
        let settings = json!({"hooks":{event:[{"hooks":[]}, group]}});
        assert_eq!(
            ErrorChain::new(&rejected(dir.path(), settings.to_string())).to_string(),
            format!("invalid hook at `hooks.{event}[1].hooks[2]`: {problem}")
        );
    }
    let group = json!({"hooks":[with("timeout", json!(-3))]});
    let error = rejected(dir.path(), json!({"hooks":{"Stop":[group]}}).to_string());
    assert!(
        matches!(
            error,
            ClaudeSettingsError::Hook {
                event: CommandEvent::Stop,
                group: 0,
                hook: 0,
                source: HookEntryError::Timeout(_),
            }
        ),
        "{error:?}"
    );
}

proptest! {
    #[test]
    fn exact_lists_never_match_a_substring(name in "[a-z_][a-z_0-9-]{0,24}", sep in "[,|]") {
        let group = format!("other {sep} {name}");
        let selector = Selector::new(CommandEvent::PreToolUse, &group, 0).unwrap();
        prop_assert!(selector.matches(&proposal(&name)));
        let decorated = format!("x{name}x");
        prop_assert!(!selector.matches(&proposal(&decorated)));
    }
}
