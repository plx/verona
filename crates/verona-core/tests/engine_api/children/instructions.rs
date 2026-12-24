//! A child starts with the instruction files of its preamble, and not with
//! those that its parent has reached since (#797).
use super::*;
use verona_core::scheduler::SchedulerConfig;
use verona_exec::env::Roots;
use verona_instructions::InstructionLoader;
use verona_tools_fs::{read::ReadTool, state::FileStateTracker};

#[tokio::test]
async fn a_child_does_not_get_the_files_that_its_parent_reached() {
    let f = Fixture::new();
    std::fs::create_dir(f.root.join("sub")).unwrap();
    for (path, text) in [
        ("AGENTS.md", "Root rules."),
        ("sub/AGENTS.md", "Sub rules."),
        ("sub/file.txt", "contents"),
    ] {
        std::fs::write(f.root.join(path), text).unwrap();
    }
    let read = || Turn::new().tool_call("read", "read", json!({"path": "sub/file.txt"}));
    let done = || Turn::new().text("Done.");
    let script = [read(), done(), read(), done()];
    let provider = ScriptedProvider::new(script.into_iter().fold(Script::new(), Script::turn));

    let mut tools = ToolRegistry::new();
    let tool = ReadTool::new(Arc::new(FileStateTracker::new()));
    tools.register(ToolOrigin::Builtin, Arc::new(tool)).unwrap();
    let loader = InstructionLoader::new(&f.root);
    let roots = Roots::new(f.root.canonicalize().unwrap()).unwrap();
    let load = SchedulerConfig::default().load_instructions(&loader, &roots);
    let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools);
    preamble.set_instructions(Arc::new(load.unwrap()));
    let engine = f
        .builder_with_tools(provider.clone(), tools, false, &[], None)
        .preambles(move |_| Ok(preamble.clone()))
        .permissions(SchedulerConfig {
            instructions: Some(loader),
            ..SchedulerConfig::default()
        })
        .build();

    let parent = engine.open(start()).await.unwrap();
    parent.submit(message(&parent)).await.unwrap();
    parent.wait_idle().await.unwrap();
    let child = engine
        .spawn_child(&parent, SystemIdGen.next_id(), "Read the file.")
        .await
        .unwrap();
    child.join().await.unwrap();
    for session in [&parent, child.handle()] {
        let state = replayed(session).await;
        let sources: Vec<_> = state.snapshots.keys().collect();
        assert_eq!(sources, ["instructions", "instructions:sub"]);
    }
    // How often the system prompt and the messages of each request have it.
    let counts = |text: &str| {
        let requests = provider.canonical_requests().into_iter();
        let count = |value: String| value.matches(text).count();
        requests
            .map(|request| {
                let system = serde_json::to_string(&request.preamble.system).unwrap();
                let items = serde_json::to_string(&request.items).unwrap();
                (count(system), count(items))
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(counts("Root rules."), [(1, 0); 4]);
    assert_eq!(counts("Sub rules."), [(0, 0), (0, 1), (0, 0), (0, 1)]);
}
