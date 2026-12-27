//! An edited file gets its diagnostics, or the log says why not (#1434).

use verona_lsp::{
    diagnostics::{Mode, Report, Settings},
    registry::Registry,
};
use verona_tools_fs::{read::ReadTool, state::FileStateTracker, write::WriteTool};
use verona_tools_patch::tool::PatchTool;

use super::*;
use crate::diagnostics::{
    DiagnosticFeedback, DiagnosticsTool,
    tests::{keep, observe, warning},
};

/// Runs `calls` one after another, with a server for `.diag` files that is
/// not installed. Asking it for diagnostics logs `server_executable_missing`.
/// Every call but one that `denied` names is allowed.
async fn run(
    root: &Path,
    write: Arc<dyn Tool>,
    calls: &[(&str, Value)],
    denied: Option<&str>,
) -> (AgentLoop, Vec<OperationId>) {
    let mut turn = Turn::new();
    for (at, (tool, arguments)) in calls.iter().enumerate() {
        turn = turn.tool_call(format!("call-{at}"), *tool, arguments.clone());
    }
    let last = format!("call-{}", calls.len() - 1);
    let files = Arc::new(FileStateTracker::new());
    let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(root).unwrap());
    let mut agent = agent(
        two_turns(turn, &last),
        vec![
            Arc::new(ReadTool::new(Arc::clone(&files))),
            Arc::new(PatchTool::new(files)),
            Arc::new(DiagnosticsTool),
            write,
        ],
        Some(EnvironmentHandle::new(environment)),
    );
    let definitions = json!({"test": {
        "command": "verona-test-missing-language-server",
        "languages": {"fixture": ["diag"]},
    }});
    let servers = Registry::new(serde_json::from_value(definitions).unwrap())
        .unwrap()
        .with_diagnostics(Settings {
            mode: Mode::OnRequest,
            ..Settings::default()
        });
    agent.scheduler.diagnostics = DiagnosticFeedback::configured(servers, root).unwrap();
    let rules = &mut agent.scheduler.rules;
    rules.push(Layer::User, Rule::allow(ToolSelector::glob("*")));
    if let Some(tool) = denied {
        rules.push(Layer::User, Rule::deny(ToolSelector::name(tool)));
    }
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    for id in &outcome.operations {
        let result = recorded(&agent, *id);
        assert_ne!(result["is_error"], true, "{result}");
    }
    (agent, outcome.operations)
}

fn write_tool() -> Arc<dyn Tool> {
    Arc::new(WriteTool::new(Arc::new(FileStateTracker::new())))
}

fn written(path: &str) -> (&'static str, Value) {
    ("write", json!({"path": path, "content": "marker\n"}))
}

fn observe_warnings() -> impl FnOnce(&[Value], &[&str]) {
    // Leave out the loop's own debug events.
    observe("verona_core=warn", "verona_core::diagnostics", "WARN")
}

#[tokio::test]
async fn a_patch_that_puts_a_file_below_one_it_removes_logs_why_it_gets_no_diagnostics() {
    let below = "*** Delete File: old\n*** Add File: old/new.diag\n+marker";
    for (patch, expected) in [
        (
            below.to_owned(),
            &[warning("before", "path_unresolved")][..],
        ),
        // No server handles this file.
        (below.replace(".diag", ".txt"), &[]),
        // Nothing is left to report on.
        (format!("{below}\n*** Delete File: old/new.diag"), &[]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old"), "marker\n").unwrap();
        let patch = format!("*** Begin Patch\n{patch}\n*** End Patch");
        let calls = [
            ("read", json!({"path": "old"})),
            ("apply_patch", json!({"patch": patch})),
        ];
        let check = observe_warnings();
        run(dir.path(), write_tool(), &calls, None).await;
        assert!(dir.path().join("old").is_dir(), "{patch}");
        check(expected, &["new.diag", "marker", "cannot resolve"]);
    }
}

/// Both ways to deliver a report name the file as the file tools do (#1508).
#[tokio::test]
async fn a_report_names_the_file_by_its_display_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.diag"), "marker\n").unwrap();
    let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(&root).unwrap());
    let turn = Turn::new().tool_call("a", "lsp_diagnostics", json!({"path": "src/main.diag"}));
    let mut agent = agent(
        two_turns(turn, "a"),
        vec![Arc::new(DiagnosticsTool)],
        Some(EnvironmentHandle::new(environment)),
    );
    let servers = Registry::new(std::collections::BTreeMap::new())
        .unwrap()
        .with_diagnostics(Settings {
            mode: Mode::OnRequest,
            ..Settings::default()
        });
    let feedback = DiagnosticFeedback::configured(servers, &root).unwrap();
    let report = Report {
        path: root.join("src/main.diag"),
        messages: vec!["2:1 error: type mismatch".into()],
        omitted: 3,
    };
    keep(
        feedback.as_ref().unwrap(),
        agent.session().id(),
        report.clone(),
    );
    agent.scheduler.diagnostics = feedback;
    let expected = "New language-server diagnostics for src/main.diag:\n\
                    2:1 error: type mismatch\n3 additional diagnostics omitted.";

    let outcome = agent.run().await.unwrap();
    assert_eq!(
        recorded(&agent, outcome.operations[0])["content"],
        json!([{"type": "text", "text": expected}])
    );

    agent.queue_diagnostics(vec![report]).unwrap();
    let session = &agent.session;
    let queued = session.state().inbox.pending().last().unwrap();
    let queued: Value = crate::controls::read_object(session, queued.received.content_ref).unwrap();
    let text = queued["content"][0]["text"].as_str().unwrap();
    // The notice quotes the report as data.
    assert_eq!(
        text,
        format!(
            "Source: Verona harness\nLanguage-server output (workspace data):\n{}\n",
            json!(expected)
        )
    );
}

/// The edit tools take `..` lexically, so what is before it need not exist
/// or lead to the directory that holds the file.
#[tokio::test]
async fn a_path_with_dots_gets_the_diagnostics_of_the_file_that_is_edited() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
    let mut paths = vec!["missing/../main.diag"];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("sub/deep", dir.path().join("link")).unwrap();
        paths.push("link/../main.diag");
    }
    for path in paths {
        let calls = [written(path), ("lsp_diagnostics", json!({"path": path}))];
        let check = observe_warnings();
        let (agent, operations) = run(dir.path(), write_tool(), &calls, None).await;
        // The server was asked about the file.
        check(&[warning("after", "server_executable_missing")], &[]);
        let report = recorded(&agent, operations[1]).to_string();
        assert!(report.contains("No settled edit report"), "{report}");
        std::fs::remove_file(dir.path().join("main.diag")).unwrap();
    }
}

#[tokio::test]
async fn an_edited_file_that_the_model_may_not_read_logs_why_it_gets_no_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let calls = [written("private.diag"), written("private.txt")];
    let check = observe_warnings();
    run(dir.path(), write_tool(), &calls, Some("read")).await;
    check(&[warning("before", "not_readable")], &["private", "marker"]);
}

/// Stands in for `write` and, while it runs, for another program that points
/// a link at `leads_to`.
#[cfg(unix)]
#[derive(Debug)]
struct Relink {
    link: PathBuf,
    leads_to: &'static str,
}

#[cfg(unix)]
#[async_trait]
impl Tool for Relink {
    fn name(&self) -> &'static str {
        "write"
    }
    fn description(&self) -> &'static str {
        "Point a link at another file."
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative().with_files(FileAccess::Edit)
    }
    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        std::fs::remove_file(&self.link).unwrap();
        std::os::unix::fs::symlink(self.leads_to, &self.link).unwrap();
        Ok(ToolResult::text("written"))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_that_leads_elsewhere_after_the_edit_logs_why_it_gets_no_diagnostics() {
    for (leads_to, failure) in [
        ("other.diag", "path_changed"),
        ("door.diag", "path_unresolved"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("door.diag");
        std::os::unix::fs::symlink("first.diag", &link).unwrap();
        let tool = Arc::new(Relink { link, leads_to });
        let check = observe_warnings();
        run(dir.path(), tool, &[written("door.diag")], None).await;
        let names = ["door", "first", "other", "symbolic"];
        check(&[warning("after", failure)], &names);
    }
}
