//! A call that names a path the model may not see is refused before anyone is
//! asked to approve it (#873). So is one on a path that an unreadable ignore
//! file might hide (#1295).

use std::collections::BTreeMap;

use verona_lsp::{
    diagnostics::{Mode, Settings},
    registry::Registry,
    symbols::SymbolTool,
};
use verona_permissions::approval::{ApprovalDecision, Approver, ApproverUnavailable};
use verona_tools_fs::{edit, glob, grep, image, list, read, state::FileStateTracker, write};
use verona_tools_patch::selection::{EditPolicy, EditStyle};
use verona_tools_patch::tool::{PatchAccess, PatchTool};

use super::refusals::assert_refused;
use super::*;

/// A person who allows every call, and may hide `.veronaignore` patterns
/// before answering.
#[derive(Debug, Default)]
struct Person {
    asked: Mutex<Vec<String>>,
    hides: Option<(PathBuf, &'static str)>,
}

#[async_trait]
impl Approver for Person {
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<ApprovalDecision, ApproverUnavailable> {
        self.asked.lock().unwrap().push(request.tool.clone());
        if let Some((file, patterns)) = &self.hides {
            std::fs::write(file, patterns).unwrap();
        }
        Ok(ApprovalDecision::AllowOnce)
    }
}

/// `vault/key.txt` is hidden, and `plain.txt` and `app.log` are not. Git
/// ignores `app.log`.
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("vault")).unwrap();
    for (name, text) in [
        (".veronaignore", "vault/\n"),
        (".gitignore", "*.log\n"),
        ("vault/key.txt", "marker\n"),
        ("plain.txt", "marker\n"),
        ("app.log", "marker\n"),
    ] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    dir
}

/// The file tools, each with `visibility`, and a shell.
pub(super) fn tools(root: &Path, visibility: &PathVisibility) -> Vec<Arc<dyn Tool>> {
    let files = Arc::new(FileStateTracker::new());
    let seen = || visibility.clone();
    let lsp = SymbolTool::new(Registry::new(BTreeMap::new()).unwrap(), root).unwrap();
    vec![
        Arc::new(read::ReadTool::new(Arc::clone(&files)).with_visibility(seen())),
        Arc::new(image::ViewImageTool::new(Arc::clone(&files)).with_visibility(seen())),
        Arc::new(edit::EditTool::new(Arc::clone(&files)).with_visibility(seen())),
        Arc::new(edit::MultiEditTool::new(Arc::clone(&files)).with_visibility(seen())),
        Arc::new(write::WriteTool::new(Arc::clone(&files)).with_visibility(seen())),
        Arc::new(PatchTool::new(files).with_visibility(seen())),
        Arc::new(glob::GlobTool::with_config(glob::GlobConfig {
            visibility: seen(),
            ..glob::GlobConfig::default()
        })),
        Arc::new(list::ListTool::with_config(list::ListConfig {
            visibility: seen(),
            ..list::ListConfig::default()
        })),
        Arc::new(grep::GrepTool::with_config(grep::GrepConfig {
            visibility: seen(),
            ..grep::GrepConfig::default()
        })),
        Arc::new(lsp.with_visibility(seen())),
        Arc::new(crate::diagnostics::DiagnosticsTool),
        Arc::new(verona_exec::shell_tool::ShellTool::new()),
    ]
}

/// Runs `calls` in one response, with `person` to approve them. A request
/// offers either `apply_patch` or `edit` and `multi_edit`, so `calls` must not
/// mix them. Returns the agent, the calls' operations and the tools that the
/// person was asked about.
async fn run(
    root: &Path,
    calls: &[(&str, Value)],
    visibility: PathVisibility,
    rule: Option<Rule>,
    person: Person,
) -> (AgentLoop, Vec<OperationId>, Vec<String>) {
    let mut turn = Turn::new();
    for (at, (tool, arguments)) in calls.iter().enumerate() {
        turn = turn.tool_call(format!("call-{at}"), *tool, arguments.clone());
    }
    let last = format!("call-{}", calls.len() - 1);
    let patches = calls.iter().any(|(tool, _)| *tool == "apply_patch");
    let style = if patches {
        EditStyle::Patch
    } else {
        EditStyle::ExactReplace
    };
    let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(root).unwrap());
    let mut agent = agent_with_preamble(
        two_turns(turn, &last),
        tools(root, &visibility),
        Some(EnvironmentHandle::new(environment)),
        |prompt, tools| {
            let mut preamble = RequestPreamble::assemble(prompt, tools);
            preamble.set_editing(Some(EditPolicy {
                default: Some(style),
                ..EditPolicy::default()
            }));
            preamble
        },
    );
    let servers = Registry::new(BTreeMap::new())
        .unwrap()
        .with_diagnostics(Settings {
            mode: Mode::OnRequest,
            ..Settings::default()
        });
    let person = Arc::new(person);
    agent.scheduler.visibility = visibility;
    agent.scheduler.diagnostics =
        crate::diagnostics::DiagnosticFeedback::configured(servers, root).unwrap();
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::<Person>::clone(&person));
    if let Some(rule) = rule {
        agent.scheduler.rules.push(Layer::User, rule);
    }
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.operations.len(), calls.len());
    let asked = person.asked.lock().unwrap().clone();
    (agent, outcome.operations, asked)
}

fn patch(body: &str) -> Value {
    json!({"patch": format!("*** Begin Patch\n{body}\n*** End Patch")})
}

/// The refusal that a file tool gives by itself when it runs.
async fn own_refusal(agent: &AgentLoop, tool: &str, arguments: &Value) -> String {
    let env = agent.shared_environment().unwrap();
    let handle = if tool == "apply_patch" {
        let hidden = env.roots().primary().join("vault/key.txt");
        let paths = BTreeMap::from([(PathBuf::from("vault/key.txt"), hidden)]);
        EnvironmentHandle::new(PatchAccess::new(Arc::clone(env), paths))
    } else {
        agent.setup.environment.clone().unwrap()
    };
    let context = ToolContext::new(agent.session.next_id()).with_environment(handle);
    let result = agent.setup.tools.call(tool, &context, arguments.clone());
    let result = serde_json::to_value(result.await).unwrap();
    let text = result["content"][0]["text"].as_str().unwrap().to_owned();
    let (_, reason) = text.split_once("Permission denied: ").expect(&text);
    reason.to_owned()
}

/// One call by each tool on `vault/key.txt` or on `vault`, in two responses
/// that do not mix the ways to edit.
fn calls_in_the_vault() -> [Vec<(&'static str, Value)>; 2] {
    let key = "vault/key.txt";
    let calls = vec![
        ("read", json!({"path": key})),
        ("view_image", json!({"path": key})),
        ("glob", json!({"path": "vault", "pattern": "**"})),
        ("list", json!({"path": "vault"})),
        ("grep", json!({"path": "vault", "pattern": "marker"})),
        ("grep", json!({"path": key, "pattern": "marker"})),
        (
            "edit",
            json!({"path": key, "old_string": "marker", "new_string": "new"}),
        ),
        (
            "multi_edit",
            json!({"path": key, "edits": [{"old_string": "marker", "new_string": "new"}]}),
        ),
        ("write", json!({"path": key, "content": "new"})),
        // The tools that change a file name it relative to the root.
        (
            "write",
            json!({"path": "./vault/key.txt", "content": "new"}),
        ),
        ("lsp", json!({"path": key, "operation": "document_symbols"})),
        ("lsp_diagnostics", json!({"path": key})),
    ];
    let patches = vec![(
        "apply_patch",
        patch("*** Update File: vault/key.txt\n@@\n-marker\n+new"),
    )];
    [calls, patches]
}

/// Whatever the permission rules say, each tool's own refusal comes before
/// the question. Every refusal holds `expected`.
async fn assert_no_one_is_asked(root: &Path, expected: &str) {
    for effect in [Effect::Ask, Effect::Allow, Effect::Deny] {
        for calls in calls_in_the_vault() {
            let rule = Rule::new(effect, ToolSelector::glob("*"));
            let visibility = PathVisibility::default();
            let (agent, operations, asked) =
                run(root, &calls, visibility, Some(rule), Person::default()).await;
            assert_eq!(asked, [""; 0], "{effect:?}");
            for (id, (tool, arguments)) in operations.iter().zip(&calls) {
                let reason = if tool.starts_with("lsp") {
                    // The language tools take only what the scheduler
                    // authorized, and read the file as `read` does.
                    own_refusal(&agent, "read", &json!({"path": "vault/key.txt"})).await
                } else {
                    own_refusal(&agent, tool, arguments).await
                };
                assert!(reason.contains(expected), "{tool}: {reason}");
                let text = format!("Permission denied for {tool}: {reason}");
                assert_refused(&agent, *id, &text, &reason);
            }
        }
    }
    let kept = std::fs::read_to_string(root.join("vault/key.txt")).unwrap();
    assert_eq!(kept, "marker\n");
}

#[tokio::test]
async fn no_one_is_asked_about_a_hidden_path() {
    let dir = workspace();
    let expected = " is excluded by a .veronaignore file, ";
    Box::pin(assert_no_one_is_asked(dir.path(), expected)).await;
}

/// An ignore file that nobody can read might hide the path, so the call has no
/// more chance than one on a hidden path (#1295).
#[tokio::test]
async fn no_one_is_asked_about_a_path_that_an_unreadable_ignore_file_might_hide() {
    let dir = workspace();
    std::fs::remove_file(dir.path().join(".veronaignore")).unwrap();
    std::fs::create_dir(dir.path().join("vault/.veronaignore")).unwrap();
    let expected = " cannot be checked, because the ignore file `vault/.veronaignore` cannot be \
                    read: it is a directory. ";
    Box::pin(assert_no_one_is_asked(dir.path(), expected)).await;

    // An edit that ran all the same would get no diagnostics.
    let calls = [("read", json!({"path": "plain.txt"}))];
    let visibility = PathVisibility::default();
    let (agent, operations, _) = run(dir.path(), &calls, visibility, None, Person::default()).await;
    assert_ne!(recorded(&agent, operations[0])["is_error"], true);
    for (path, readable) in [("vault/key.txt", false), ("plain.txt", true)] {
        assert_eq!(gets_diagnostics(&agent, path).await, readable, "{path}");
    }
}

/// Whether an edit of `path` would report the diagnostics for it.
async fn gets_diagnostics(agent: &AgentLoop, path: &str) -> bool {
    let target = agent
        .diagnostic_path(
            &json!({"path": path}),
            agent.shared_environment(),
            agent.tool_paths().unwrap().as_ref(),
            &Matcher::new(&RuleSet::new(), PathBases::default()).unwrap(),
            PermissionMode::Default,
        )
        .await;
    target.unwrap().readable()
}

/// The answer does not say whether a hidden file or directory exists, though
/// `glob`, `list` and `grep` look for theirs before they ask the filter.
#[tokio::test]
async fn a_refusal_does_not_say_whether_the_path_exists() {
    let dir = workspace();
    std::fs::write(dir.path().join(".veronaignore"), "vault*\n").unwrap();
    let mut answers = Vec::new();
    for path in ["vault", "vault-missing"] {
        let calls = [
            ("glob", json!({"path": path, "pattern": "**"})),
            ("list", json!({"path": path})),
            ("grep", json!({"path": path, "pattern": "marker"})),
            ("read", json!({"path": path})),
        ];
        let visibility = PathVisibility::default();
        let (agent, operations, _) =
            run(dir.path(), &calls, visibility, None, Person::default()).await;
        let denials: Vec<String> = operations
            .iter()
            .map(|id| recorded(&agent, *id)["denial"].as_str().unwrap().to_owned())
            .map(|reason| reason.replace(path, "PATH"))
            .collect();
        answers.push(denials);
    }
    assert!(answers[0][0].starts_with("`PATH` is excluded by a .veronaignore file"));
    assert_eq!(answers[0], answers[1]);
}

/// A search rule such as `.gitignore`'s hides nothing from the model. Nor does
/// the filter speak for a command, which can go anywhere once it runs.
#[cfg(unix)]
#[tokio::test]
async fn a_person_still_decides_about_every_other_path() {
    let dir = workspace();
    let calls = [
        ("read", json!({"path": "app.log"})),
        (
            "edit",
            json!({"path": "app.log", "old_string": "marker", "new_string": "edited"}),
        ),
        ("write", json!({"path": "new.log", "content": "written\n"})),
        ("shell", json!({"command": "cat key.txt", "cwd": "vault"})),
    ];
    let patches = [("apply_patch", patch("*** Add File: added.log\n+patched"))];
    for (calls, expected) in [
        (&calls[..], &["edit", "write", "shell"][..]),
        (&patches, &["apply_patch"]),
    ] {
        let visibility = PathVisibility::default();
        let (agent, operations, asked) =
            run(dir.path(), calls, visibility, None, Person::default()).await;
        assert_eq!(asked, expected);
        for id in operations {
            let result = recorded(&agent, id);
            assert_ne!(result["is_error"], true, "{result}");
        }
    }
    for (name, text) in [
        ("app.log", "edited\n"),
        ("new.log", "written\n"),
        ("added.log", "patched\n"),
    ] {
        let found = std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(found, text, "{name}");
    }
}

#[tokio::test]
async fn the_scheduler_asks_the_filter_that_the_host_gave_it() {
    let hides = |names: &[&str]| {
        PathVisibility::from_ignore_files(names.iter().map(|n| n.parse().unwrap()).collect())
    };
    let dir = workspace();
    std::fs::write(dir.path().join(".other"), "plain.txt\n").unwrap();
    let calls = ["vault/new.txt", "plain.txt"]
        .map(|path| ("write", json!({"path": path, "content": "new"})));
    for (names, refused) in [
        (&[][..], [false, false]),
        (&[".other"], [false, true]),
        (&[".veronaignore", ".other"], [true, true]),
    ] {
        let (agent, operations, asked) =
            run(dir.path(), &calls, hides(names), None, Person::default()).await;
        assert_eq!(
            asked.len(),
            refused.iter().filter(|refused| !**refused).count(),
            "{names:?}"
        );
        for (id, refused) in operations.into_iter().zip(refused) {
            let denial = &recorded(&agent, id)["denial"];
            assert_eq!(denial.is_string(), refused, "{names:?}: {denial}");
        }
    }
}

/// The scheduler's answer is about the files as they were when it looked, so
/// the tool still asks the filter.
#[tokio::test]
async fn a_file_that_is_hidden_during_the_approval_is_refused_by_its_tool() {
    let dir = workspace();
    let ignore = dir.path().join(".veronaignore");
    let calls = [("write", json!({"path": "secret.txt", "content": "new"}))];
    let person = Person {
        hides: Some((ignore, "secret.txt\n")),
        ..Person::default()
    };
    let visibility = PathVisibility::default();
    let (agent, operations, asked) = run(dir.path(), &calls, visibility, None, person).await;
    assert_eq!(asked, ["write"]);
    let result = recorded(&agent, operations[0]);
    assert_eq!(result["denial"], Value::Null);
    assert_eq!(result["approval"]["decision"]["kind"], "allow-once");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Permission denied: `secret.txt` is excluded by a .veronaignore file"),
        "{text}"
    );
    assert!(!dir.path().join("secret.txt").exists());
}

/// macOS volumes ignore letter case by default, so a call can spell a hidden
/// path in another case without a link to follow.
#[tokio::test]
async fn another_letter_case_of_a_hidden_path_is_hidden() {
    let dir = workspace();
    let key = "VAULT/key.txt";
    if !dir.path().join(key).exists() {
        // A volume that tells case apart has no such spelling.
        return;
    }
    let calls = [
        ("read", json!({"path": key})),
        ("write", json!({"path": key, "content": "new"})),
        ("lsp", json!({"path": key, "operation": "document_symbols"})),
        ("lsp_diagnostics", json!({"path": key})),
    ];
    let patches = [("apply_patch", patch("*** Delete File: VAULT/key.txt"))];
    for calls in [&calls[..], &patches] {
        let visibility = PathVisibility::default();
        let (agent, operations, asked) =
            run(dir.path(), calls, visibility, None, Person::default()).await;
        assert_eq!(asked, [""; 0]);
        for (id, (tool, _)) in operations.into_iter().zip(calls) {
            let denial = recorded(&agent, id)["denial"].to_string();
            let expected = format!("\"`{key}` is excluded by a .veronaignore file, ");
            assert!(denial.starts_with(&expected), "{tool}: {denial}");
        }
        // An edit that ran all the same would get no diagnostics.
        assert!(!gets_diagnostics(&agent, key).await);
    }
}

/// The scheduler asks about every spelling of a path at once, so a file in a
/// hidden directory is not named, whatever is wrong with it (#1296).
#[tokio::test]
async fn another_letter_case_names_no_ignore_file_in_a_hidden_directory() {
    let dir = workspace();
    // A volume that tells case apart needs the second name for this.
    std::fs::create_dir_all(dir.path().join("VAULT/.veronaignore")).unwrap();
    let key = "VAULT/key.txt";
    let calls = [
        ("read", json!({"path": key})),
        ("write", json!({"path": key, "content": "new"})),
        ("list", json!({"path": "VAULT"})),
    ];
    let visibility = PathVisibility::default().case_insensitive(true);
    let (agent, operations, asked) =
        run(dir.path(), &calls, visibility, None, Person::default()).await;
    assert_eq!(asked, [""; 0]);
    for (id, (tool, arguments)) in operations.into_iter().zip(&calls) {
        let denial = recorded(&agent, id)["denial"].as_str().unwrap().to_owned();
        let path = arguments["path"].as_str().unwrap();
        let expected = format!("`{path}` is excluded by a .veronaignore file, ");
        assert!(denial.starts_with(&expected), "{tool}: {denial}");
    }
}

/// A patch is refused for any one of its paths, and a path for any name that
/// its links give it.
#[cfg(unix)]
#[tokio::test]
async fn every_path_of_a_patch_and_every_hop_is_checked_before_the_question() {
    use std::os::unix::fs::symlink;

    let dir = workspace();
    symlink("vault/key.txt", dir.path().join("door")).unwrap();
    symlink("../plain.txt", dir.path().join("vault/out")).unwrap();
    symlink("vault/out", dir.path().join("chain")).unwrap();
    let excluded = |path: &str| format!("`{path}` is excluded by a .veronaignore file, ");
    let leads = "leads, through a symbolic link, to a path a .veronaignore file excludes, ";
    let follows = "follows symbolic links through a path a .veronaignore file excludes, ";
    let add = "*** Add File: first.txt\n+one\n";
    let calls = [
        (
            "apply_patch",
            patch(&format!("{add}*** Add File: vault/new.txt\n+two")),
            excluded("vault/new.txt"),
        ),
        (
            "apply_patch",
            patch(&format!("{add}*** Delete File: vault/key.txt")),
            excluded("vault/key.txt"),
        ),
        // The first in the order of the patch.
        (
            "apply_patch",
            patch(
                "*** Update File: plain.txt\n*** Move to: vault/z.txt\n@@\n-marker\n+new\n\
                 *** Add File: vault/a.txt\n+two",
            ),
            excluded("vault/z.txt"),
        ),
        (
            "apply_patch",
            patch(&format!("{add}*** Update File: door\n@@\n-marker\n+new")),
            format!("`door` {leads}"),
        ),
        (
            "write",
            json!({"path": "door", "content": "new"}),
            format!("`door` {leads}"),
        ),
        (
            "write",
            json!({"path": "chain", "content": "new"}),
            format!("`chain` {follows}"),
        ),
    ];
    let made = calls.clone().map(|(tool, arguments, _)| (tool, arguments));
    let visibility = PathVisibility::default();
    let (agent, operations, asked) =
        run(dir.path(), &made, visibility, None, Person::default()).await;
    assert_eq!(asked, [""; 0]);
    for (id, (_, arguments, expected)) in operations.into_iter().zip(&calls) {
        let denial = recorded(&agent, id)["denial"].as_str().unwrap().to_owned();
        assert!(denial.starts_with(expected), "{arguments}: {denial}");
    }
    assert!(!dir.path().join("first.txt").exists());
    for name in ["plain.txt", "vault/key.txt"] {
        let kept = std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(kept, "marker\n", "{name}");
    }
}
