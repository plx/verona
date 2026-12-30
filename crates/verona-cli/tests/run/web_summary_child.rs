//! A child session's auxiliary answer stays inside its tool boundary (#274).

use super::{
    Arc, Mock, MockServer, ModelIndexer, ProjectStore, QUESTION, ResponseTemplate, Value, json,
    method, object,
};
use verona_core::{
    api::{ChildStatus, EngineBuilder, SessionReader},
    r#loop::{LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
    roles::RoleProviders,
};
use verona_model::{
    id::{IdGen, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_prompt::system::SystemPrompt;
use verona_protocol::command::{ClientCommand, Command};
use verona_provider::{adapter::Credentials, event::StopReason};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::registry::{ToolOrigin, ToolRegistry};
use verona_tools_web::fetch::WebFetch;

fn engine(
    store: Arc<ProjectStore>,
    provider: ScriptedProvider,
    limit: u32,
) -> verona_core::api::Engine {
    let config = verona_config::load::Loader::new()
        .defaults(verona_roles::defaults::builtin_table().expect("standard roles"))
        .flag("providers.priority.global=['scripted']")
        .flag("providers.scripted.roles.main.model=scripted")
        .flag("permissions.default_mode=bypass")
        .flag(format!("budgets.child.iterations={limit}"))
        .load()
        .expect("child limits");
    let catalog = verona_catalog::snapshot::from_models_dev_value(
        json!({"scripted":{"models":{"scripted":{"tool_call":true,"limit":{"context":10000,"output":1000}}}}}),
        None,
    )
    .expect("fixture model");
    let mut tools = ToolRegistry::new();
    tools
        .register(
            ToolOrigin::Builtin,
            Arc::new(WebFetch::new().expect("open web client")),
        )
        .expect("register fetch");
    let mut roles = RoleProviders::new(catalog);
    roles.register("scripted", Arc::new(provider.clone()), Credentials::None);
    EngineBuilder::new(
        store,
        SessionProjectAssigned {
            project_id: "demo".into(),
            basis: ProjectBasis::Declared,
            working_directory: None,
            source: None,
        },
        LoopSetup {
            adapter: Arc::new(provider),
            credentials: Credentials::None,
            preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
            tools: Arc::new(tools),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("scripted")),
        },
    )
    .config(config)
    .roles(roles)
    .build()
}

#[tokio::test]
async fn only_a_child_answer_can_enter_the_parent_inbox() {
    for (limit, reject, requests, status, answer) in [
        (2, true, 2, ChildStatus::Stopped, ""),
        (2, false, 2, ChildStatus::Stopped, ""),
        (4, true, 3, ChildStatus::Completed, "child answer"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ProjectStore::open(dir.path(), Arc::new(ModelIndexer)).unwrap());
        let page = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("Tuesday.", "text/plain"))
            .expect(1)
            .mount(&page)
            .await;
        let summary = Turn::new().text("private summary");
        let summary = if reject {
            summary
                .tool_call("other", "web_fetch", json!({}))
                .stop(StopReason::EndTurn)
        } else {
            summary
        };
        let script = Script::new()
            .turn(Turn::new().tool_call(
                "page",
                "web_fetch",
                json!({"url":page.uri(),"prompt":QUESTION}),
            ))
            .turn(summary)
            .turn(Turn::new().text("child answer"));
        let provider = ScriptedProvider::new(script);
        let engine = engine(Arc::clone(&store), provider.clone(), limit);
        let parent = engine
            .open(ClientCommand::new(
                "start/1",
                Command::StartSession {
                    cwd: None,
                    controls: vec![],
                },
            ))
            .await
            .unwrap();
        let task = SystemIdGen.next_id();
        let child = engine
            .spawn_child(&parent, task, "read schedule")
            .await
            .unwrap();
        let result = child.join().await.unwrap();
        let sent = provider.canonical_requests();
        assert_eq!(sent.len(), requests, "{result:?}");
        assert_eq!(sent[1].preamble.tools, []);
        assert_eq!(page.received_requests().await.unwrap().len(), 1);
        assert_eq!(result.status, status);
        assert_eq!(result.text, answer);
        let state = parent.reader().offload(SessionReader::state).await.unwrap();
        let received = &state.inbox.get(result.message).unwrap().received;
        let reply: Value = object(&store, received.content_ref);
        assert!(!reply.to_string().contains("private summary"));
        let repeated = engine
            .spawn_child(&parent, task, "read schedule")
            .await
            .unwrap();
        assert_eq!(repeated.join().await.unwrap(), result);
    }
}
