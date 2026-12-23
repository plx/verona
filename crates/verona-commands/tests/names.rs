//! Command and agent names are validated once, by every source (#775).

#![cfg(test)]

use std::{collections::BTreeMap, path::Path, sync::Arc};
use verona_commands::{
    agent::{Agent, AgentName},
    claude::{self, Sources},
    command::{Command, CommandName, without_slash},
    discover::{LocatedCommand, Origin},
    registry::{
        CommandInfo, Registry, RegistryError,
        mcp::{self, Prompt, PromptClient},
    },
};

const VALID: [&str; 5] = [
    "review",
    "maintenance:describe",
    "mcp__fixture__summarize",
    "r\u{e9}sum\u{e9}",
    ".hidden",
];
const INVALID: [&str; 11] = [
    "",
    "two words",
    "tab\there",
    "line\nbreak",
    "ideographic\u{3000}space",
    "a/b",
    "a\\b",
    "/review",
    "nul\0byte",
    "escape\u{1b}[2J",
    "control\u{9b}2J",
];

#[test]
fn command_and_agent_names_share_one_rule() {
    for text in VALID {
        assert_eq!(CommandName::new(text).unwrap().as_str(), text);
        assert_eq!(AgentName::new(text).unwrap().as_str(), text);
    }
    for text in INVALID {
        assert!(CommandName::new(text).is_err(), "{text:?}");
        assert!(text.parse::<AgentName>().is_err(), "{text:?}");
    }
}

#[test]
fn names_serialize_as_bare_strings_and_deserialize_through_the_check() {
    let name = CommandName::new("maintenance:describe").unwrap();
    assert_eq!(
        serde_json::to_string(&name).unwrap(),
        r#""maintenance:describe""#
    );
    assert_eq!(
        serde_json::from_str::<CommandName>(r#""maintenance:describe""#).unwrap(),
        name
    );
    let agent = AgentName::new("auditor").unwrap();
    assert_eq!(serde_json::to_string(&agent).unwrap(), r#""auditor""#);
    for text in ["", "two words", "a/b"] {
        let json = serde_json::to_string(text).unwrap();
        let error = serde_json::from_str::<CommandName>(&json).unwrap_err();
        assert!(error.to_string().contains("use a command name"), "{error}");
        let error = serde_json::from_str::<AgentName>(&json).unwrap_err();
        assert!(error.to_string().contains("use an agent name"), "{error}");
    }
}

#[test]
fn typed_names_lose_exactly_one_leading_slash() {
    assert_eq!(without_slash("/review"), "review");
    assert_eq!(without_slash("review"), "review");
    assert_eq!(without_slash("//review"), "/review");
    assert_eq!(
        CommandName::from_typed("/review").unwrap().as_str(),
        "review"
    );
    assert_eq!(
        CommandName::from_typed("review").unwrap().as_str(),
        "review"
    );
    for typed in ["//review", "/", "", "/two words"] {
        assert!(CommandName::from_typed(typed).is_err(), "{typed:?}");
    }
}

#[derive(Debug)]
struct Silent;

impl PromptClient for Silent {
    fn get<'a>(&'a self, _: &'a str, _: BTreeMap<String, String>) -> mcp::Response<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

fn prompt(name: &str) -> Prompt {
    serde_json::from_value(serde_json::json!({"name": name})).expect("MCP prompt descriptor")
}

/// One command from each source: a native file, a Claude file in a
/// subdirectory and an MCP prompt.
fn registry() -> Registry {
    let mut registry = Registry::new();
    let path = Path::new("/project/.verona/commands/review.md");
    let native = Command::parse(path, "---\ndescription: Review.\n---\nReview it.")
        .expect("valid native command");
    registry
        .register_file(LocatedCommand {
            origin: Origin::Project,
            path: path.to_owned(),
            command: native,
        })
        .expect("register the native command");
    let relative = Path::new("maintenance/describe.md");
    let imported = claude::command(relative, "Describe $0.", &Sources::default())
        .expect("valid Claude command");
    registry
        .register_file(LocatedCommand {
            origin: Origin::User,
            path: Path::new("/home/.claude/commands").join(relative),
            command: imported.value,
        })
        .expect("register the Claude command");
    registry
        .register_mcp("fixture", vec![prompt("summarize")], Arc::new(Silent))
        .expect("register the MCP prompt");
    registry
}

#[test]
fn every_source_registers_a_command_name() {
    let names = registry()
        .list()
        .map(|info| info.name.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "help",
            "maintenance:describe",
            "mcp__fixture__summarize",
            "review"
        ]
    );
}

#[test]
fn listed_commands_keep_their_json() {
    for info in registry().list() {
        let json = serde_json::to_string(info).unwrap();
        let decoded: CommandInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(&decoded, info);
        assert_eq!(serde_json::to_string(&decoded).unwrap(), json);
    }
    let stored = r#"{"name":"maintenance:describe","description":"Describe $0.","argument_hint":null,"source":{"type":"file","origin":"user","path":"/home/.claude/commands/maintenance/describe.md"}}"#;
    let decoded: CommandInfo = serde_json::from_str(stored).unwrap();
    assert_eq!(decoded.name.as_str(), "maintenance:describe");
    assert_eq!(serde_json::to_string(&decoded).unwrap(), stored);
}

#[tokio::test]
async fn lookups_take_the_name_with_or_without_one_slash() {
    let registry = registry();
    assert!(registry.template("review").is_some());
    assert!(registry.template("/review").is_some());
    assert!(registry.template("//review").is_none());
    assert!(registry.invoke("/review", &[], "").await.is_ok());
    let Err(RegistryError::Unknown(name)) = registry.invoke("//review", &[], "").await else {
        panic!("a second slash is part of the name");
    };
    assert_eq!(name, "/review");
}

#[test]
fn claude_agents_with_an_empty_name_are_rejected() {
    for name in ["\"\"", "\"   \"", "two-Words", "a/b"] {
        let source = format!("---\nname: {name}\ndescription: Checks.\n---\nCheck it.");
        let error =
            claude::agent(Path::new("checker.md"), &source, &Sources::default()).expect_err(name);
        assert!(
            matches!(error, claude::ClaudeImportError::Field("name")),
            "{name}: {error}"
        );
    }
}

#[test]
fn native_agents_are_named_by_a_valid_file_stem() {
    let source = "---\ndescription: Audits.\n---\nAudit it.";
    let agent = Agent::parse(Path::new("auditor.md"), source).unwrap();
    assert_eq!(agent.name.as_str(), "auditor");
    assert!(Agent::parse(Path::new("two words.md"), source).is_err());
}
