//! A scripted model delegates, steers and collects a detached task (#291, #744).
use super::*;
use std::sync::Mutex;
use verona_commands::agent::Agent;
use verona_content::block::ContentBlock;
use verona_core::roles::RoleProviders;
use verona_model::id::MessageId;
use verona_provider::adapter::AdapterInfo;
use verona_testkit::scripted::Matcher;

fn child_profile() -> Agent {
    Agent::parse(
        std::path::Path::new("auditor.md"),
        "---\ndescription: Audits the task.\nrole: reviewer\nmodel: {provider: worker, model: auditor-model}\ntools: []\n---\nLimit the audit to observable facts.\n"
    ).expect("valid named profile")
}

fn ask_for_task(tx: tokio::sync::oneshot::Sender<MessageId>) -> Matcher {
    let tx = Mutex::new(Some(tx));
    Matcher::new("read the spawned task ID", move |r| {
        let Some(answer) = r
            .items
            .iter()
            .flat_map(|i| i.item.tool_results())
            .find(|r| r.call_id.as_str() == "spawn")
        else {
            return false;
        };
        let [ContentBlock::Text(notice), ContentBlock::Text(text)] = answer.content.as_slice()
        else {
            return false;
        };
        if notice.text != verona_permissions::provenance::TOOL_NOTICE {
            return false;
        }
        let Ok(value) = serde_json::from_str::<Value>(&text.text) else {
            return false;
        };
        let Some(id) = value["task_id"].as_str().and_then(|s| s.parse().ok()) else {
            return false;
        };
        if let Some(tx) = tx.lock().expect("test sender lock").take() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a test that has ended does not wait for the ID"
            )]
            let _ = tx.send(id);
        }
        true
    })
}

fn delegated_engine(
    f: &Fixture,
    parent: ScriptedProvider,
    child: ScriptedProvider,
    agent: Agent,
) -> verona_core::api::Engine {
    let mut roles =
        RoleProviders::new(verona_catalog::snapshot::bundled().expect("bundled catalog"));
    roles.register("worker", Arc::new(child), Credentials::None);
    let config = verona_config::load::Loader::new()
        .flag("permissions.default_mode=bypass")
        .load()
        .expect("host config");
    f.builder_with_provider(parent)
        .config(config)
        .roles(roles)
        .with_child_tools([agent])
        .build()
}

#[tokio::test(start_paused = true)]
async fn parent_spawns_named_agent_sends_guidance_and_uses_the_returned_result() {
    let f = Fixture::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let p = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "spawn",
                "child_spawn",
                json!({"task":"Audit the files.","agent":"auditor"}),
            ))
            .turn(
                Turn::new()
                    .expect(ask_for_task(tx))
                    .delay(Duration::from_secs(1))
                    .tool_call("other", "change", json!({})),
            ),
    );
    let worker = ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("worker", "1"))
            .turn(Turn::new().delay(Duration::from_secs(4)).tool_call(
                "blocked",
                "change",
                json!({"record":"should be blocked"}),
            ))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("Check both files."))
                    .text("Both files agree."),
            ),
    );
    let engine = delegated_engine(&f, p.clone(), worker.clone(), child_profile());
    let parent = engine.open(start()).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    let task = tokio::time::timeout(Duration::from_secs(15), rx)
        .await
        .unwrap()
        .unwrap();
    p.push(Turn::new().tool_call(
        "send",
        "child_send",
        json!({"task_id":task,"message":"Check both files."}),
    ));
    p.push(Turn::new().expect(Matcher::tool_result("send")).tool_call(
        "await",
        "child_wait",
        json!({"task_id":task}),
    ));
    p.push(
        Turn::new()
            .expect(Matcher::tool_result("await"))
            .expect(Matcher::contains_text("Both files agree."))
            .text("The two files agree, according to the audit."),
    );
    parent.wait_idle().await.unwrap();
    p.assert_finished();
    worker.assert_finished();
    assert_eq!(p.canonical_requests().len(), 5);
    assert_eq!(worker.canonical_requests().len(), 2);
    for request in worker.canonical_requests() {
        assert_eq!(request.model.as_str(), "auditor-model");
        assert_eq!(request.preamble.tools, []);
        assert!(
            request
                .preamble
                .system
                .iter()
                .any(|block| block.text.contains("observable facts"))
        );
    }
    assert!(!f.root.join("effects").exists());
    let state = replayed(&parent).await;
    let child = state.outbox.get(task).unwrap().sent.target_session_id;
    let returns = state
        .inbox
        .messages()
        .filter(|m| m.received.in_reply_to == Some(task))
        .count();
    assert_eq!(returns, 1);
    drop((engine, parent));
    check_after_restart(&f, child).await;
}

async fn check_after_restart(f: &Fixture, child: SessionId) {
    let altered = Agent::parse(
        std::path::Path::new("auditor.md"),
        "---\ndescription: Changed\ntools: [change]\n---\nDifferent instructions.",
    )
    .expect("parse alternative profile");
    let fresh = ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("worker", "1"))
            .turn(Turn::new().text("resumed")),
    );
    let next = ScriptedProvider::new(Script::new().turn(Turn::new().text("grandchild")));
    let engine = delegated_engine(f, next.clone(), fresh.clone(), altered);
    let resumed = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: child },
        ))
        .await
        .expect("resume detached child");
    resumed
        .submit(message(&resumed))
        .await
        .expect("submit resumed task");
    resumed.wait_idle().await.expect("finish resumed task");
    let request = &fresh.canonical_requests()[0];
    assert_eq!(request.preamble.tools, []);
    assert!(
        request
            .preamble
            .system
            .iter()
            .any(|block| block.text.contains("observable facts"))
    );
    let grandchild = engine
        .spawn_child(&resumed, SystemIdGen.next_id(), "keep the inherited limits")
        .await
        .expect("delegate grandchild");
    assert_eq!(
        grandchild
            .join()
            .await
            .expect("collect grandchild result")
            .text,
        "grandchild"
    );
    assert_eq!(next.canonical_requests()[0].preamble.tools, []);
}

#[tokio::test]
async fn model_tools_reject_unknown_or_malformed_profiles_and_another_parents_task() {
    let f = Fixture::new();
    let task: MessageId = SystemIdGen.next_id();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().text("private result"))
            .turn(Turn::new().tool_call("other", "child_wait", json!({"task_id":task})))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("unknown child task"))
                    .tool_call(
                        "unknown",
                        "child_spawn",
                        json!({"agent":"typo","task":"work"}),
                    ),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("unknown child agent typo"))
                    .tool_call(
                        "malformed",
                        "child_spawn",
                        json!({"agent":"two words","task":"work"}),
                    ),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text(
                        "Invalid arguments: use an agent name",
                    ))
                    .text("No child was started."),
            ),
    );
    let config = verona_config::load::Loader::new()
        .flag("permissions.default_mode=bypass")
        .load()
        .unwrap();
    let engine = f
        .builder_with_provider(provider.clone())
        .config(config)
        .with_child_tools([child_profile()])
        .build();
    let first = engine.open(start()).await.unwrap();
    let child = engine
        .spawn_child(&first, task, "private task")
        .await
        .unwrap();
    child.join().await.unwrap();
    let other = engine
        .open(ClientCommand::new(
            "second-parent",
            Command::StartSession {
                cwd: None,
                controls: vec![],
            },
        ))
        .await
        .unwrap();
    other.submit(message(&other)).await.unwrap();
    other.wait_idle().await.unwrap();
    provider.assert_finished();
    let state = replayed(&other).await;
    assert!(state.session.children.is_empty());
    for req in provider.canonical_requests().iter().skip(1) {
        assert!(
            !serde_json::to_string(&req.items)
                .unwrap()
                .contains("private result")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_child_wait_releases_only_the_waiter_and_join_can_be_retried() {
    use verona_protocol::event::Ephemeral;
    let f = Fixture::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let model = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "spawn",
                "child_spawn",
                json!({"task":"Review the example.","agent":"auditor"}),
            ))
            .turn(
                Turn::new()
                    .expect(ask_for_task(tx))
                    .delay(Duration::from_secs(1))
                    .tool_call("next", "change", json!({})),
            ),
    );
    let worker = ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("worker", "1"))
            .turn(
                Turn::new()
                    .delay(Duration::from_secs(60))
                    .text("Review complete."),
            ),
    );
    let engine = delegated_engine(&f, model.clone(), worker.clone(), child_profile());
    let parent = engine.open(start()).await.unwrap();
    let mut events = parent.reader().subscribe(Seq::ZERO).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    let task = rx.await.unwrap();
    model.push(Turn::new().tool_call("first-wait", "child_wait", json!({"task_id":task})));
    let interrupted = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.try_next().await.unwrap().unwrap();
            if let ClientEvent::Ephemeral(frame) = event
                && let Ephemeral::ToolCallProgress { operation, .. } = frame.event
            {
                parent
                    .submit(ClientCommand::new(
                        "interrupt",
                        Command::Interrupt {
                            session: parent.id(),
                        },
                    ))
                    .await
                    .unwrap();
                parent.wait_idle().await.unwrap();
                break operation;
            }
        }
    })
    .await
    .expect("the wait must not outlast the interruption");
    let state = replayed(&parent).await;
    assert_eq!(
        state.operations.get(interrupted).unwrap().state,
        verona_model::operation::OperationState::Cancelled
    );
    assert!(
        !state
            .inbox
            .messages()
            .any(|msg| msg.received.in_reply_to == Some(task))
    );
    model.push(Turn::new().tool_call("second-wait", "child_wait", json!({"task_id":task})));
    model.push(
        Turn::new()
            .expect(Matcher::contains_text("Review complete."))
            .text("Received."),
    );
    parent
        .submit(ClientCommand::new(
            "retry",
            Command::SendMessage {
                session: parent.id(),
                content: vec![InputPart::text("Collect the finished review.")],
            },
        ))
        .await
        .unwrap();
    parent.wait_idle().await.unwrap();
    model.assert_finished();
    worker.assert_finished();
    let state = replayed(&parent).await;
    assert_eq!(
        state
            .inbox
            .messages()
            .filter(|m| m.received.in_reply_to == Some(task))
            .count(),
        1
    );
}

/// The parent's file tools, with both editing interfaces.
fn file_tools() -> ToolRegistry {
    use verona_tools_fs::{
        edit::{EditTool, MultiEditTool},
        read::ReadTool,
        state::FileStateTracker,
        write::WriteTool,
    };
    let files = Arc::new(FileStateTracker::new());
    let mut tools = ToolRegistry::new();
    let builtins: [Arc<dyn Tool>; 5] = [
        Arc::new(ReadTool::new(Arc::clone(&files))),
        Arc::new(EditTool::new(Arc::clone(&files))),
        Arc::new(MultiEditTool::new(Arc::clone(&files))),
        Arc::new(WriteTool::new(Arc::clone(&files))),
        Arc::new(verona_tools_patch::tool::PatchTool::new(files)),
    ];
    for tool in builtins {
        tools
            .register(ToolOrigin::Builtin, tool)
            .expect("register file tool");
    }
    tools
}

/// A Claude agent that disallows `Edit`, imported against the parent's tools.
fn reviewer_without_edit(tools: &ToolRegistry) -> Agent {
    use verona_commands::{
        agent::ModelPin,
        claude::{Sources, agent},
    };
    let mut sources = Sources {
        tools: tools.names().map(str::to_owned).collect(),
        ..Sources::default()
    };
    sources.models.insert(
        "worker".into(),
        ModelPin {
            provider: "worker".into(),
            model: "auditor-model".into(),
        },
    );
    agent(
        std::path::Path::new("reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews without editing.\nmodel: worker\ndisallowedTools: Edit\n---\nReport problems only.",
        &sources,
    )
    .expect("import Claude agent")
    .value
}

/// A child model that tries to add a file with `apply_patch` and reports the refusal.
fn patching_worker() -> ScriptedProvider {
    let patch = "*** Begin Patch\n*** Add File: notes.txt\n+patched\n*** End Patch";
    ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("worker", "1"))
            .turn(Turn::new().tool_call("patch", "apply_patch", json!({"patch":patch})))
            .turn(
                Turn::new()
                    .expect(Matcher::new("apply_patch was refused", |request| {
                        request
                            .items
                            .iter()
                            .flat_map(|i| i.item.tool_results())
                            .any(|r| r.call_id.as_str() == "patch" && r.is_error)
                    }))
                    .expect(Matcher::contains_text("unknown tool apply_patch"))
                    .text("I could not edit the file."),
            ),
    )
}

#[tokio::test(start_paused = true)]
async fn a_claude_agent_without_edit_cannot_patch_files() {
    let f = Fixture::new();
    let tools = file_tools();
    let profile = reviewer_without_edit(&tools);
    let allowed = profile.metadata.tools.clone().expect("frozen tool ceiling");
    for removed in ["edit", "multi_edit", "apply_patch"] {
        assert!(!allowed.contains(removed), "{removed} stays allowed");
    }
    assert!(allowed.contains("write") && allowed.contains("read"));

    let (tx, rx) = tokio::sync::oneshot::channel();
    let parent = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "spawn",
                "child_spawn",
                json!({"task":"Review notes.txt.","agent":"reviewer"}),
            ))
            .turn(Turn::new().expect(ask_for_task(tx)).text("Started.")),
    );
    let worker = patching_worker();
    let mut roles =
        RoleProviders::new(verona_catalog::snapshot::bundled().expect("bundled catalog"));
    roles.register("worker", Arc::new(worker.clone()), Credentials::None);
    // Bypass mode would allow the patch, so only the tool ceiling can refuse it.
    let config = verona_config::load::Loader::new()
        .flag("permissions.default_mode=bypass")
        .load()
        .expect("host config");
    let engine = f
        .builder_with_tools(parent.clone(), tools, false, &[], None)
        .config(config)
        .roles(roles)
        .with_child_tools([profile])
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    let task = tokio::time::timeout(Duration::from_secs(15), rx)
        .await
        .unwrap()
        .unwrap();
    handle.wait_idle().await.unwrap();
    parent.push(Turn::new().tool_call("await", "child_wait", json!({"task_id":task})));
    parent.push(
        Turn::new()
            .expect(Matcher::contains_text("I could not edit the file."))
            .text("The reviewer made no edits."),
    );
    handle
        .submit(ClientCommand::new(
            "collect",
            Command::SendMessage {
                session: handle.id(),
                content: vec![InputPart::text("Collect the review.")],
            },
        ))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    parent.assert_finished();
    worker.assert_finished();
    let offered = worker.canonical_requests()[0]
        .preamble
        .tools
        .iter()
        .map(|t| t.spec.name().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(offered, ["read", "write"]);
    assert!(!f.root.join("notes.txt").exists());
}
