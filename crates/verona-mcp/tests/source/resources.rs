//! Resource and prompt dispatch through real registries over stdio (#234).

use super::*;
use verona_commands::registry::{Invocation, Registry, mcp::Role};
use verona_tools::meta::ToolMeta;

const LIST: &str = "mcp__docs__verona_list_resources";
const READ: &str = "mcp__docs__verona_read_resource";

async fn source(dir: &Path, lifecycle: Lifecycle, mode: &str) -> Arc<McpSource> {
    Arc::new(
        McpSource::connect(stdio_fixture(dir, "resources.py", mode), lifecycle, LIMIT)
            .await
            .expect("connect to local resources server"),
    )
}

async fn mounted(server: Arc<McpSource>) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools
        .attach_source(
            ToolOrigin::mcp("docs".parse().unwrap()),
            SourceTrust::Untrusted,
            server,
        )
        .await
        .expect("mount resource tools");
    tools
}

#[tokio::test]
async fn configured_resource_tools_obey_the_same_local_allow_and_deny_lists() {
    use verona_config::load::Loader;
    use verona_credentials::environment::SecretEnvironment;
    use verona_mcp::config::Servers;

    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.toml");
    let script = PathBuf::from(verona_testkit::package_path!("tests/fixtures/resources.py"));
    std::fs::write(
        &user,
        format!(
            r#"[mcp.servers.docs]
command = {}
args = [{}, "mixed"]
enabled_tools = ["verona_list_resources", "verona_read_resource"]
disabled_tools = ["verona_read_resource"]
"#,
            json!(python()),
            json!(script)
        ),
    )
    .unwrap();
    let config = Loader::new().user_file(user).load().unwrap();
    let servers = Servers::discover(
        &config,
        &config_root(dir.path()),
        dir.path(),
        false,
        None,
        &SecretEnvironment::default(),
    )
    .unwrap();
    let mut tools = ToolRegistry::new();
    servers.attach(&mut tools, LIMIT).await.unwrap();
    assert_eq!(tools.definitions().len(), 1);
    assert!(tools.contains(LIST));
    let snapshot: verona_mcp::catalog::Snapshot = serde_json::from_value(
        tools
            .source_snapshot(&ToolOrigin::mcp("docs".parse().unwrap()))
            .unwrap()
            .clone(),
    )
    .unwrap();
    assert_eq!(snapshot.offered.len(), 1);
    assert_eq!(snapshot.offered[0].name.as_str(), "echo");
    assert_eq!(snapshot.resource_tools.len(), 2);
    assert_eq!(
        snapshot.enabled.into_iter().collect::<Vec<_>>(),
        ["verona_list_resources"]
    );
    let ctx = ToolContext::new(test_operation_id(1));
    assert!(tools.try_call(LIST, &ctx, json!({})).await.is_ok());
    assert!(
        tools
            .try_call(READ, &ctx, json!({"uri":"test:data"}))
            .await
            .is_err()
    );
    let log = std::fs::read_to_string(dir.path().join("methods")).unwrap();
    assert!(!log.contains("resources/read"));
}

#[tokio::test]
async fn both_eras_page_resources_and_read_all_parts_through_the_tool_registry() {
    for lifecycle in [Lifecycle::Initialize, Lifecycle::Discover] {
        let dir = tempfile::tempdir().unwrap();
        let server = source(dir.path(), lifecycle, "resources").await;
        let tools = mounted(Arc::clone(&server)).await;
        let ctx = ToolContext::new(test_operation_id(1));
        assert_eq!(tools.definitions().len(), 2);
        assert_eq!(*tools.get(READ).unwrap().meta(), ToolMeta::conservative());
        let first = tools.try_call(LIST, &ctx, json!({})).await.unwrap();
        let page = first.structured.unwrap();
        assert_eq!(page, json!({"resources":[],"nextCursor":""}));
        let second = tools
            .try_call(LIST, &ctx, json!({"cursor":page["nextCursor"]}))
            .await
            .unwrap();
        let page = second.structured.unwrap();
        assert_eq!(
            page,
            json!({"resources":[{"uri":"file:///remote/guide","name":"manual","mimeType":"text/plain","size":1}]})
        );
        let uri = &page["resources"][0]["uri"];
        let read = tools
            .try_call(READ, &ctx, json!({"uri":uri}))
            .await
            .unwrap();
        let model: Value = serde_json::from_str(&read.joined_text()).unwrap();
        assert_eq!(
            model,
            json!({"contents":[
                {"uri":uri,"mimeType":"text/plain","text":"Résumé"},
                {"uri":"test:data","mimeType":"application/octet-stream","blob":"AQID"}
            ]})
        );
        assert_eq!(read.structured, Some(model));
        server.shutdown().await;
    }
}

#[tokio::test]
async fn prompts_have_named_arguments_and_keep_order_and_media_in_the_command_registry() {
    for lifecycle in [Lifecycle::Initialize, Lifecycle::Discover] {
        let dir = tempfile::tempdir().unwrap();
        let server = source(dir.path(), lifecycle, "mixed").await;
        let tools = mounted(Arc::clone(&server)).await;
        assert!(tools.contains(READ));
        assert!(tools.contains("mcp__docs__echo"));
        assert!(!tools.contains("mcp__docs__review"));
        let mut commands = Registry::new();
        commands
            .register_mcp(
                "docs",
                server.list_prompts().await.unwrap(),
                Arc::<McpSource>::clone(&server),
            )
            .unwrap();
        assert!(
            commands
                .list()
                .any(|cmd| cmd.name.as_str() == "mcp__docs__overview")
        );
        let cmd = commands
            .list()
            .find(|cmd| cmd.name.as_str() == "mcp__docs__review")
            .unwrap();
        assert_eq!(cmd.argument_hint.as_deref(), Some("<topic> [format]"));
        assert_eq!(cmd.description, "Review notes");
        let name = "/mcp__docs__review";
        assert!(commands.invoke(name, &[], "").await.is_err());
        let args = ["notes".to_owned(), ".md".to_owned()];
        let Invocation::Mcp { messages } = commands.invoke(name, &args, "").await.unwrap() else {
            panic!("expected an MCP prompt")
        };
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(
            messages[0].content,
            json!({"type":"text","text":"notes.md"})
        );
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(
            messages[1].content,
            json!({"type":"image","mimeType":"image/png","data":"AA=="})
        );
        let error = commands
            .invoke(name, &["large".into()], "")
            .await
            .unwrap_err();
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            "MCP prompt mcp__docs__review: MCP server: resource or prompt exceeds the size limit"
        );
        if matches!(lifecycle, Lifecycle::Discover) {
            let error = commands
                .invoke(name, &["continue".into()], "")
                .await
                .unwrap_err();
            assert!(ErrorChain::new(&error).to_string().contains("continuation"));
        }
        server.shutdown().await;
        assert!(commands.invoke(name, &args, "").await.is_err());
    }
}

#[tokio::test]
async fn listing_a_prompt_catalogue_rejects_unbounded_pagination_and_aggregate_overflow() {
    for (mode, message) in [("huge", "size limit"), ("endless", "too many prompt pages")] {
        let dir = tempfile::tempdir().unwrap();
        let server = source(dir.path(), Lifecycle::Discover, mode).await;
        let error = server.list_prompts().await.unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
        server.shutdown().await;
    }
}

#[tokio::test]
async fn malformed_arguments_oversized_pages_and_multipart_overflow_return_only_errors() {
    let dir = tempfile::tempdir().unwrap();
    let server = source(dir.path(), Lifecycle::Discover, "resources").await;
    let tools = mounted(Arc::clone(&server)).await;
    let ctx = ToolContext::new(test_operation_id(1));
    for (tool, args) in [
        (LIST, json!({"cursor":null})),
        (READ, json!({})),
        (READ, json!({"uri":" "})),
        (READ, json!({"uri":"test:data","_meta":{}})),
    ] {
        assert!(matches!(
            tools.try_call(tool, &ctx, args).await,
            Err(ToolError::InvalidArguments { .. })
        ));
    }
    for (tool, args, message) in [
        (LIST, json!({"cursor":"large"}), "size limit"),
        (READ, json!({"uri":"test:large"}), "size limit"),
        (READ, json!({"uri":"test:missing"}), "missing"),
        (READ, json!({"uri":"test:continue"}), "continuation"),
    ] {
        let error = tools.call(tool, &ctx, args).await;
        assert!(error.is_error);
        assert!(error.structured.is_none());
        assert!(error.joined_text().len() < 100);
        assert!(error.joined_text().contains(message), "{error:?}");
    }
    server.shutdown().await;
    let log = std::fs::read_to_string(dir.path().join("methods")).unwrap();
    assert_eq!(log.matches("resources/list").count(), 1);
    assert_eq!(log.matches("resources/read").count(), 3);
}

#[tokio::test]
async fn cancellation_reaches_the_server_and_a_restart_cannot_redirect_the_old_tool() {
    let dir = tempfile::tempdir().unwrap();
    let server = source(dir.path(), Lifecycle::Initialize, "resources").await;
    let tools = mounted(Arc::clone(&server)).await;
    let token = CancellationToken::new();
    let ctx = ToolContext::new(test_operation_id(1)).with_cancellation(token.clone());
    let (result, id) = tokio::join!(
        tools.try_call(READ, &ctx, json!({"uri":"test:wait"})),
        async {
            let id = wait_file(&dir.path().join("waiting")).await;
            token.cancel();
            id
        }
    );
    assert!(matches!(result, Err(ToolError::Cancelled)));
    assert_eq!(wait_file(&dir.path().join("cancelled")).await, id);
    std::fs::write(dir.path().join("replace"), "").unwrap();
    server.restart().await.unwrap();
    assert!(server.list_prompts().await.unwrap().is_empty());
    assert!(
        server
            .list()
            .await
            .unwrap_err()
            .to_string()
            .contains("reserved")
    );
    let error = tools
        .try_call(
            READ,
            &ToolContext::new(test_operation_id(1)),
            json!({"uri":"test:data"}),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("does not support resources"));
    let log = std::fs::read_to_string(dir.path().join("methods")).unwrap();
    assert!(!log.contains("tools/call"));
    assert_eq!(log.matches("resources/read").count(), 1);
    server.shutdown().await;
}
