//! Registry precedence, MCP participation, argument handling and atomic refresh (#237).

#![cfg(test)]

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};
use verona_commands::{
    command::Command,
    discover::{LocatedCommand, Origin},
    registry::{
        Invocation, Registry, RegistryError, Source,
        mcp::{self, Message, Prompt, PromptClient, Role},
    },
};
use verona_tools::result::ToolError;
use verona_types::error::ErrorChain;

fn local(name: &str, origin: Origin, body: &str) -> LocatedCommand {
    let path = Path::new("/test").join(format!("{name}.md"));
    let text = format!("---\ndescription: Example.\nargument_hint: INPUT\n---\n{body}");
    let command = Command::parse(&path, &text).expect("valid local command fixture");
    LocatedCommand {
        origin,
        path,
        command,
    }
}

#[tokio::test]
async fn sources_and_override_order_match_the_command_that_is_invoked() {
    let mut registry = Registry::new();
    registry
        .register_file(local("demo", Origin::Project, "project {{ args[0] }}"))
        .unwrap();
    registry
        .register_file(local("demo", Origin::User, "user"))
        .unwrap();
    registry
        .register_file(local("help", Origin::User, "shadow"))
        .unwrap();
    let listing = registry.list().collect::<Vec<_>>();
    assert_eq!(
        listing.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["demo", "help"]
    );
    assert!(matches!(
        listing[0].source,
        Source::File {
            origin: Origin::Project,
            ..
        }
    ));
    assert!(matches!(
        listing[0].shadowed[..],
        [Source::File {
            origin: Origin::User,
            ..
        }]
    ));
    assert_eq!(listing[0].argument_hint.as_deref(), Some("INPUT"));
    let Invocation::Template(result) = registry
        .invoke("/demo", &["supplied".into()], "supplied")
        .await
        .unwrap()
    else {
        panic!("expected local template")
    };
    assert_eq!(result.goal, "project supplied");
    let Invocation::Help { commands } = registry.invoke("help", &[], "").await.unwrap() else {
        panic!("expected built-in help")
    };
    assert_eq!(commands, listing.into_iter().cloned().collect::<Vec<_>>());
    assert!(
        registry
            .invoke("help", &["bad".into()], "bad")
            .await
            .is_err()
    );
    assert!(registry.invoke("missing", &[], "").await.is_err());
}

#[derive(Debug, Default)]
struct Server {
    calls: Mutex<Vec<(String, BTreeMap<String, String>)>>,
}

impl PromptClient for Server {
    fn get<'a>(&'a self, name: &'a str, arguments: BTreeMap<String, String>) -> mcp::Response<'a> {
        Box::pin(async move {
            if name == "error" {
                return Err(ToolError::failed("server unavailable"));
            }
            self.calls
                .lock()
                .expect("record prompt calls")
                .push((name.into(), arguments));
            Ok(vec![
                Message {
                    role: Role::User,
                    content: serde_json::json!({"type":"image","data":"abc","mimeType":"image/png"}),
                },
                Message {
                    role: Role::Assistant,
                    content: serde_json::json!({"type":"text","text":"Ready."}),
                },
            ])
        })
    }
}

fn prompt(name: &str) -> Prompt {
    serde_json::from_value(serde_json::json!({"name":name, "description":"A server prompt.", "arguments":[{"name":"subject","required":true},{"name":"tone"}]})).expect("MCP prompt descriptor")
}

#[test]
fn mcp_namespaces_use_tool_rules_while_prompts_keep_command_spelling() {
    let mut registry = Registry::new();
    let initial = registry.list().count();
    for server in ["my.server", "équipe", "_leading", "trailing_", "a__b"] {
        assert!(
            registry
                .register_mcp(
                    server,
                    vec![prompt("summarize")],
                    Arc::new(Server::default()),
                )
                .is_err(),
            "{server}"
        );
    }
    assert_eq!(registry.list().count(), initial);
    registry
        .register_mcp(
            "my-server_1",
            vec![prompt("_résumé.v1_")],
            Arc::new(Server::default()),
        )
        .unwrap();
    assert!(
        registry
            .list()
            .any(|entry| entry.name.as_str() == "mcp__my-server_1___résumé.v1_")
    );
    assert!(
        registry
            .register_mcp(
                "my-server_1",
                vec![prompt("bad__prompt")],
                Arc::new(Server::default()),
            )
            .is_err()
    );
}

#[tokio::test]
async fn mcp_prompts_list_invoke_refresh_and_preserve_multimodal_order() {
    let server = Arc::new(Server::default());
    let mut registry = Registry::new();
    registry
        .register_mcp(
            "fixture",
            vec![prompt("summarize"), prompt("error")],
            Arc::<Server>::clone(&server),
        )
        .unwrap();
    let name = "mcp__fixture__summarize";
    let entry = registry.list().find(|e| e.name.as_str() == name).unwrap();
    assert_eq!(entry.argument_hint.as_deref(), Some("<subject> [tone]"));
    assert_eq!(
        entry.source,
        Source::Mcp {
            server: "fixture".into(),
            prompt: "summarize".into()
        }
    );
    let good = vec!["an issue".into()];
    let Invocation::Mcp { messages } = registry.invoke(name, &good, "an issue").await.unwrap()
    else {
        panic!("expected server prompt")
    };
    assert_eq!(messages[0].content["type"], "image");
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(
        server.calls.lock().unwrap()[0],
        (
            "summarize".into(),
            BTreeMap::from([("subject".into(), "an issue".into())])
        )
    );
    assert!(registry.invoke(name, &[], "").await.is_err());
    assert!(
        registry
            .invoke(name, &["a".into(), "b".into(), "c".into()], "a b c")
            .await
            .is_err()
    );
    assert_eq!(server.calls.lock().unwrap().len(), 1);
    let error = registry
        .invoke("mcp__fixture__error", &good, "an issue")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, RegistryError::Mcp { source, .. }
            if *source == ToolError::failed("server unavailable")),
        "{error:?}"
    );
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "MCP prompt mcp__fixture__error: server unavailable"
    );
    assert!(
        registry
            .register_mcp(
                "fixture",
                vec![prompt("new"), prompt("new")],
                Arc::<Server>::clone(&server)
            )
            .is_err()
    );
    assert!(registry.list().any(|e| e.name.as_str() == name));
    assert!(
        registry
            .register_file(local(name, Origin::User, "collision"))
            .is_err()
    );
    registry
        .register_file(local("mcp__fixture__taken", Origin::Project, "local"))
        .unwrap();
    assert!(
        registry
            .register_mcp(
                "fixture",
                vec![prompt("taken")],
                Arc::<Server>::clone(&server)
            )
            .is_err()
    );
    assert!(registry.list().any(|e| e.name.as_str() == name));
    registry
        .register_mcp("fixture", vec![prompt("updated")], server)
        .unwrap();
    assert!(registry.invoke(name, &good, "an issue").await.is_err());
    assert!(
        registry
            .list()
            .any(|e| e.name.as_str() == "mcp__fixture__updated")
    );
}
