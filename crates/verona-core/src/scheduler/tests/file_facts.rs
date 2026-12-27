//! The scheduler's decisions for every registered built-in before #766.

use super::*;
use crate::api::Engine;
use file_changes::Watch;
use verona_script::{Limits, fixture::MemoryRuntime, stubs::ToolStubs};
use verona_skills::{load::LoadSkill, snapshot::Snapshot};
use verona_tools_session::{
    ask_user::AskUserTool,
    plan::{PlanTool, handoff::SubmitPlan},
};
use verona_tools_web::{
    fetch::WebFetch,
    search::{Settings, WebSearch},
};

fn all_tools(root: &Path) -> Arc<ToolRegistry> {
    let mut tools = hidden::tools(root, &PathVisibility::default());
    let search = WebSearch::configured(Settings {
        hosted: true,
        searxng_url: None,
    })
    .unwrap()
    .unwrap();
    let skills = Snapshot {
        max_listing_bytes: 1024,
        available: Vec::new(),
    };
    tools.push(Arc::new(WebFetch::new().unwrap()));
    tools.push(Arc::new(search));
    tools.push(Arc::new(PlanTool));
    tools.push(Arc::new(SubmitPlan));
    tools.push(Arc::new(AskUserTool));
    tools.push(Arc::new(LoadSkill::new(Arc::new(skills))));
    let (session, setup) = loop_fixture(Script::new(), tools, None, |prompt, registry| {
        RequestPreamble::assemble_with_deferred(prompt, registry, |tool| tool.name() == "grep")
    });
    let limits = Limits {
        execution_time: Duration::from_secs(2),
        memory_bytes: 4096,
        host_calls: 4,
        recursion_depth: 8,
    };
    let setup = setup
        .with_scope_tools()
        .unwrap()
        .with_scripts(MemoryRuntime, limits)
        .unwrap();
    Engine::test_registry(root, session, setup)
}

#[test]
fn builtins_keep_their_file_behavior() {
    use BuiltinTool::{
        ApplyPatch, ArchiveLoad, ArchiveSearch, AskUser, Edit, Glob, Grep, List, LoadSkill, Lsp,
        LspDiagnostics, MultiEdit, Read, ReadSpill, ScriptTools, Shell, SubmitPlan, ToolSearch,
        UpdatePlan, ViewImage, Write,
    };
    let dir = tempfile::tempdir().unwrap();
    let tools = all_tools(dir.path());
    assert_eq!(tools.names().count(), BuiltinTool::ALL.len());
    for builtin in BuiltinTool::ALL {
        let name = builtin.name();
        let tool = tools.get(name).unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(tool.origin(), &ToolOrigin::Builtin);
        let info = tool_info(&tools, name, None);
        let paths: &[&str] = match builtin {
            ApplyPatch => &["paths"],
            Read | ViewImage | Glob | List | Grep | Write | Edit | MultiEdit | Lsp
            | LspDiagnostics => &["path"],
            Shell => &["cwd"],
            _ => &[],
        };
        assert_eq!(info.path_args, paths, "{name}");
        assert_eq!(
            info.command_arg.as_deref(),
            (builtin == Shell).then_some("command"),
            "{name}"
        );
        assert_eq!(
            info.read_only,
            matches!(
                builtin,
                ArchiveLoad
                    | ArchiveSearch
                    | AskUser
                    | Glob
                    | Grep
                    | List
                    | LoadSkill
                    | Lsp
                    | LspDiagnostics
                    | Read
                    | ReadSpill
                    | ScriptTools
                    | SubmitPlan
                    | ToolSearch
                    | UpdatePlan
                    | ViewImage
            ),
            "{name}"
        );
        let edits = matches!(builtin, Write | Edit | MultiEdit | ApplyPatch);
        assert_eq!(info.edits_files, edits, "{name}");
        let call = ToolCallBlock::new("test", name, json!({}));
        let changed = |result: ToolResult| crate::checks::changed_file(&tools, &call, &result);
        assert_eq!(changed(ToolResult::text("done")), edits, "{name}");
        assert!(!changed(
            ToolResult::text("same").with_structured(json!({"changed":false}))
        ));
        let mut partial = ToolResult::text("partial")
            .with_structured(json!({"files":[{"action":"wrote","path":"a"}]}));
        partial.is_error = true;
        assert_eq!(changed(partial), builtin == ApplyPatch, "{name}");
        let watch = match builtin {
            Read | ViewImage => Some(Watch::Read),
            Edit | MultiEdit | Write => Some(Watch::Write),
            ApplyPatch => Some(Watch::Patch),
            _ => None,
        };
        assert_eq!(file_changes::watch(Some(tool)), watch, "{name}");
        assert_eq!(
            single_file_diagnostics(Some(tool)),
            matches!(builtin, Write | Edit | MultiEdit | LspDiagnostics),
            "{name}"
        );
        assert_eq!(
            takes_read_filter(Some(tool)),
            matches!(builtin, Read | ViewImage | List | Glob | Grep | Lsp),
            "{name}"
        );
        assert_eq!(
            also_read(Some(tool)),
            matches!(builtin, ViewImage | Lsp),
            "{name}"
        );
    }
}

#[test]
fn file_tools_keep_their_script_binding() {
    let mut registry = ToolRegistry::new();
    let tracker = Arc::new(verona_tools_fs::state::FileStateTracker::new());
    let edit = verona_tools_fs::edit::EditTool::new(tracker);
    registry
        .register(ToolOrigin::Builtin, Arc::new(edit))
        .unwrap();
    let binding = ToolStubs::from_registry(&registry).unwrap().fingerprint();
    assert_eq!(
        binding.to_string(),
        "9f255fe95ba5218a0156d6001721a8c9328429fa37f4a1da9e7bfe68443e3053"
    );
}

#[test]
fn claude_rules_and_registered_file_facts_agree() {
    use std::collections::BTreeSet;
    use verona_permissions::claude::{EDIT_RULE_TOOLS, READ_ASK_TOOLS, READ_TOOLS};
    let dir = tempfile::tempdir().unwrap();
    let tools = all_tools(dir.path());
    let files = |builtin: BuiltinTool| tools.get(builtin.name()).unwrap().builtin_files();
    let edits: BTreeSet<_> = BuiltinTool::ALL
        .into_iter()
        .filter(|&b| files(b).is_some_and(FileAccess::edits_files))
        .collect();
    assert_eq!(edits, EDIT_RULE_TOOLS.iter().copied().collect());
    for &tool in READ_TOOLS.iter().chain(READ_ASK_TOOLS) {
        let access = files(tool).unwrap();
        assert!(
            access.reveals_contents() || access.lists_paths(),
            "{}",
            tool.name()
        );
    }
}

#[test]
fn an_older_deferred_file_tool_matches_only_if_the_rest_of_its_definition_does() {
    let tracker = Arc::new(verona_tools_fs::state::FileStateTracker::new());
    let read = Arc::new(verona_tools_fs::read::ReadTool::new(tracker));
    let agent = agent_with_preamble(Script::new(), vec![read], None, |prompt, tools| {
        RequestPreamble::assemble_with_deferred(prompt, tools, |_| true)
    });
    let mut old = agent.setup.preamble.deferred_tools().definitions()[0].clone();
    assert_eq!(old.meta.files.take(), Some(FileAccess::Read));
    assert!(agent.still_offered(&old));
    old.meta.files = Some(FileAccess::Edit);
    assert!(!agent.still_offered(&old));
    old.meta.files = None;
    old.meta.read_only = false;
    assert!(!agent.still_offered(&old));
}

#[test]
fn an_extension_cannot_claim_the_hosts_edit_policy() {
    let tracker = Arc::new(verona_tools_fs::state::FileStateTracker::new());
    let edit = Arc::new(verona_tools_fs::edit::EditTool::new(tracker));
    let mut tools = ToolRegistry::new();
    let name = tools
        .register(ToolOrigin::extension("external".parse().unwrap()), edit)
        .unwrap();
    let info = tool_info(&tools, name.as_str(), None);
    assert!(!info.edits_files && info.path_args.is_empty());
    assert!(file_changes::watch(tools.get(name.as_str())).is_none());
    assert!(!single_file_diagnostics(tools.get(name.as_str())));
    let call = ToolCallBlock::new("test", name, json!({}));
    assert!(!crate::checks::changed_file(
        &tools,
        &call,
        &ToolResult::text("ok")
    ));
}
