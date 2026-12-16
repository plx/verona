//! Claude Code rule import through the public Verona permission APIs (#186).

use proptest::prelude::*;
use serde_json::json;
use verona_permissions::{
    claude::{SettingsSource, import_rules, skill_allowances},
    matcher::{Matcher, PathBases, ToolInfo},
    rule::{ArgPattern, Effect, Layer, Rule, RuleSet, ToolSelector},
};
use verona_types::PermissionMode;

fn matcher(rules: Vec<Rule>) -> Matcher {
    let mut set = RuleSet::new();
    for rule in rules {
        set.push(Layer::User, rule);
    }
    Matcher::new(&set, PathBases::new("/work").with_home("/home/reader"))
        .expect("compile imported policy")
}

#[test]
fn tool_strings_produce_expected_registrations_and_argument_patterns() {
    for (source, selector, command) in [
        ("Bash", ToolSelector::name("shell"), None),
        ("Bash(*)", ToolSelector::name("shell"), None),
        ("Bash(git:*)", ToolSelector::name("shell"), Some("git *")),
        (
            "Bash(git status)",
            ToolSelector::name("shell"),
            Some("git status"),
        ),
        (
            "Bash(printf 'two words')",
            ToolSelector::name("shell"),
            Some("printf 'two words'"),
        ),
        ("Read", ToolSelector::name("read"), None),
        ("Grep", ToolSelector::name("grep"), None),
        (
            "mcp__demo__list",
            ToolSelector::name("mcp__demo__list"),
            None,
        ),
        ("mcp__demo", ToolSelector::glob("mcp__demo__*"), None),
        (
            "mcp__demo__list_*",
            ToolSelector::glob("mcp__demo__list_*"),
            None,
        ),
    ] {
        let mut expected = Rule::allow(selector);
        if let Some(pattern) = command {
            expected = expected.with_arg(ArgPattern::command(pattern));
        }
        assert_eq!(
            import_rules(Effect::Allow, SettingsSource::Workspace, [source]).unwrap(),
            [expected],
            "{source}"
        );
    }
}

#[test]
fn path_anchors_directories_and_depth_reach_the_matcher() {
    use SettingsSource::{User, Workspace};
    for (source, rule, path, applies) in [
        (
            User,
            "Edit(/notes/**)",
            "/home/reader/.claude/notes/one.md",
            true,
        ),
        (User, "Edit(/notes/**)", "notes/one.md", false),
        (Workspace, "Edit(/notes/**)", "notes/one.md", true),
        (Workspace, "Edit(/notes/**)", "nested/notes/one.md", false),
        (Workspace, "Edit(//outside/**)", "/outside/two.txt", true),
        (Workspace, "Edit(//outside/**)", "outside/two.txt", false),
        (Workspace, "Edit(~/notes/**)", "/home/reader/notes", true),
        (
            Workspace,
            "Edit(./notes/*)",
            "notes/nested/deep/one.txt",
            true,
        ),
        (Workspace, "Edit(notes/**)", "nested/notes/one.md", false),
        (Workspace, "Edit(report.md)", "nested/report.md", true),
        (Workspace, "Edit(./report.md)", "nested/report.md", false),
    ] {
        let m = matcher(import_rules(Effect::Allow, source, [rule]).unwrap());
        for tool in ["write", "edit", "multi_edit"] {
            let info = ToolInfo::new(tool).path_arg("path");
            assert_eq!(
                m.decide(&info, &json!({"path":path}), PermissionMode::Default)
                    .effect
                    == Effect::Allow,
                applies,
                "{rule} {tool} {path}"
            );
        }
    }
    let m = matcher(import_rules(Effect::Ask, Workspace, ["Read(notes/**)"]).unwrap());
    for name in ["read", "glob", "grep", "list"] {
        let tool = ToolInfo::new(name).path_arg("path").read_only();
        assert_eq!(
            m.decide(
                &tool,
                &json!({"path":"nested/notes/sub/file"}),
                PermissionMode::Default
            )
            .effect,
            Effect::Ask
        );
    }
}

#[test]
fn skill_tokens_preserve_shell_quoting_and_filename_punctuation() {
    let spec =
        "Bash(printf 'two, words (here)') Read(./O'Brien/Finance (2024)/**), mcp__demo__list";
    let list = [
        "Bash(printf 'two, words (here)')",
        "Read(./O'Brien/Finance (2024)/**)",
        "mcp__demo__list",
    ];
    assert_eq!(
        skill_allowances(spec).unwrap(),
        import_rules(Effect::Allow, SettingsSource::Workspace, list).unwrap()
    );
    assert_eq!(
        skill_allowances("read grep").unwrap(),
        import_rules(Effect::Allow, SettingsSource::User, ["Read", "Grep"]).unwrap()
    );
    let m = matcher(skill_allowances(spec).unwrap());
    let shell = ToolInfo::new("shell").command_arg("command");
    for (cmd, expected) in [
        ("printf \"two, words (here)\"", Effect::Allow),
        ("printf 'two,' 'words (here)'", Effect::Ask),
    ] {
        assert_eq!(
            m.decide(&shell, &json!({"command":cmd}), PermissionMode::Default)
                .effect,
            expected
        );
    }
}

#[test]
fn restrictions_win_regardless_of_the_order_of_native_and_imported_rules() {
    use Effect::{Allow, Ask, Deny};
    let mut rules = import_rules(Allow, SettingsSource::Workspace, ["Bash(git:*)"]).unwrap();
    rules.extend(import_rules(Ask, SettingsSource::User, ["Bash(git log:*)"]).unwrap());
    rules.push(
        Rule::new(Deny, ToolSelector::name("shell")).with_arg(ArgPattern::command("git status")),
    );
    let shell = ToolInfo::new("shell").command_arg("command");
    let mut reversed = rules.clone();
    reversed.reverse();
    for rules in [rules, reversed] {
        let m = matcher(rules);
        for (cmd, effect) in [
            ("git", Allow),
            ("git log", Ask),
            ("git status", Deny),
            ("git log && git status", Deny),
            ("gitlog", Ask),
        ] {
            assert_eq!(
                m.decide(&shell, &json!({"command":cmd}), PermissionMode::Default)
                    .effect,
                effect
            );
        }
    }
}

#[test]
fn unsupported_rules_report_all_original_indexes_and_never_partially_import() {
    let inputs = [
        "Bash(git:*)",
        "Unknown",
        "Read(./bad)(other)",
        "Bash(command:*)",
        "Read(!draft)",
        "Bash(printf '*')",
        "Edit(../outer)",
        "Bash(:*)",
        "Bash(if:*)",
        "Read(./file)tail",
        "Bash(timeout : 15)",
        "Bash(printf 'missing)",
        "mcp__*",
    ];
    let err = import_rules(Effect::Allow, SettingsSource::User, inputs).unwrap_err();
    assert_eq!(err.effect, Effect::Allow);
    assert_eq!(err.diagnostics.len(), inputs.len() - 1);
    for (issue, expected) in err.diagnostics.iter().zip(1..inputs.len()) {
        assert_eq!(issue.index, expected);
        assert_eq!(issue.input, inputs[expected]);
        assert_ne!(issue.reason, "");
    }
    for unsupported in [
        "Read(/notes/**)",
        "WebFetch(domain:site.test)",
        "Write(./notes)",
        "Bash(run_in_background:*)",
    ] {
        assert!(import_rules(Effect::Deny, SettingsSource::User, [unsupported]).is_err());
    }
    for pattern in ["Read(./one)junk", "Bash(printf 'hello)", "Read(./nested"] {
        assert!(skill_allowances(pattern).is_err());
    }
}

proptest! {
    #[test]
    fn simple_legacy_prefixes_preserve_the_program_boundary(program in "demo[a-z0-9]{0,9}", arg in "[a-z]{1,8}") {
        let spec = format!("Bash({program}:*)");
        let m = matcher(skill_allowances(&spec).unwrap());
        let shell = ToolInfo::new("shell").command_arg("command");
        for (cmd, expected) in [(program.clone(), Effect::Allow), (format!("{program} {arg}"),Effect::Allow), (format!("{program}{arg}"),Effect::Ask)] {
            prop_assert_eq!(m.decide(&shell, &json!({"command":cmd}), PermissionMode::Default).effect, expected);
        }
    }
}
