//! Permission rules and the path policy at every hop of a chain of symbolic
//! links (#869).

use std::os::unix::fs::symlink;

use verona_permissions::rule::ArgPattern;
use verona_tools_fs::{
    edit::EditTool, glob::GlobTool, grep::GrepTool, image::ViewImageTool, list::ListTool,
    read::ReadTool, state::FileStateTracker, write::WriteTool,
};
use verona_tools_patch::tool::PatchTool;

use super::*;

/// A workspace whose `chain` passes through `private/` on its way to
/// `notes.txt`, and whose `plain` goes straight there. `chain-dir` and
/// `plain-dir` lead to `docs` in the same two ways.
struct Chains {
    agent: AgentLoop,
    paths: Arc<PathPolicy>,
    dir: tempfile::TempDir,
}

impl Chains {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("notes.txt"), "marker\n").unwrap();
        symlink("../notes.txt", root.join("private/out")).unwrap();
        symlink("private/out", root.join("chain")).unwrap();
        symlink("notes.txt", root.join("plain")).unwrap();
        symlink("../docs", root.join("private/docs")).unwrap();
        symlink("private/docs", root.join("chain-dir")).unwrap();
        symlink("docs", root.join("plain-dir")).unwrap();
        let env: SharedEnvironment = Arc::new(LocalEnvironment::new(root).unwrap());
        let files = Arc::new(FileStateTracker::new());
        let mut agent = agent(
            Script::new(),
            vec![
                Arc::new(ReadTool::new(Arc::clone(&files))),
                Arc::new(ViewImageTool::new(Arc::clone(&files))),
                Arc::new(WriteTool::new(Arc::clone(&files))),
                Arc::new(EditTool::new(Arc::clone(&files))),
                Arc::new(PatchTool::new(Arc::clone(&files))),
                Arc::new(verona_exec::shell_tool::ShellTool::new()),
            ],
            Some(EnvironmentHandle::new(env)),
        );
        agent.scheduler.file_tracker = Some(files);
        let paths = agent.tool_paths().unwrap().unwrap();
        Self { agent, paths, dir }
    }

    fn matcher(&self, rules: &[Rule]) -> Matcher {
        let mut set = RuleSet::new();
        for rule in rules {
            set.push(Layer::User, rule.clone());
        }
        Matcher::new(&set, self.agent.rule_path_bases(Some(&self.paths))).unwrap()
    }

    /// The decision on a call the path policy allows.
    async fn decide(&self, rules: &[Rule], tool: &str, arguments: Value) -> Decision {
        let call = ToolCallBlock::new("call", tool, arguments);
        let env = self.agent.shared_environment();
        let checked = self
            .agent
            .checked_arguments(
                &tool_info(&self.agent.setup.tools, tool, env),
                &call,
                &self.matcher(rules),
                Some(&self.paths),
                env,
                PermissionMode::Default,
            )
            .await;
        assert_eq!(checked.denied, None, "{tool}");
        checked.decision
    }
}

/// A rule on `private/`, for the tool named `tool`.
fn private(effect: Effect, tool: &str) -> Rule {
    Rule::new(effect, ToolSelector::name(tool)).with_arg(ArgPattern::workspace_path("private/**"))
}

/// The arguments of a call to `tool` that names `path`.
fn arguments(tool: &str, path: &str) -> Value {
    match tool {
        "write" => json!({"path": path, "content": "new"}),
        "edit" => json!({"path": path, "old_string": "marker", "new_string": "new"}),
        "apply_patch" => json!({"patch": format!(
            "*** Begin Patch\n*** Update File: {path}\n@@\n-marker\n+new\n*** End Patch"
        )}),
        "shell" => json!({"command": "pwd", "cwd": path}),
        _ => json!({"path": path}),
    }
}

#[tokio::test]
async fn a_deny_or_ask_rule_applies_to_a_name_the_path_had_on_the_way() {
    let chains = Chains::new();
    for (tool, ruled, chain, plain) in [
        ("read", "read", "chain", "plain"),
        // The rules on `read` hold for the tools that reveal the same bytes.
        ("view_image", "read", "chain", "plain"),
        ("write", "write", "chain", "plain"),
        ("edit", "edit", "chain", "plain"),
        ("apply_patch", "apply_patch", "chain", "plain"),
        // The rules on the file editing tools hold for a patch.
        ("apply_patch", "edit", "chain", "plain"),
        ("shell", "shell", "chain-dir", "plain-dir"),
    ] {
        // Allowed at both ends, and by no rule on the way.
        let top = Rule::allow(ToolSelector::name(tool)).with_arg(ArgPattern::workspace_path("*"));
        for path in [chain, plain] {
            let decision = chains
                .decide(std::slice::from_ref(&top), tool, arguments(tool, path))
                .await;
            assert_eq!(decision.effect, Effect::Allow, "{tool} {path}: {decision}");
        }
        for effect in [Effect::Deny, Effect::Ask] {
            let rules = [top.clone(), private(effect, ruled)];
            let decision = chains.decide(&rules, tool, arguments(tool, chain)).await;
            assert_eq!(decision.effect, effect, "{tool}: {decision}");
            assert_eq!(
                decision.matched_rule().map(|matched| &matched.rule),
                Some(&rules[1]),
                "{tool}"
            );
            let decision = chains.decide(&rules, tool, arguments(tool, plain)).await;
            assert_eq!(decision.effect, Effect::Allow, "{tool}: {decision}");
        }
    }
}

/// An allow rule for the middle of a chain says nothing about its ends.
#[tokio::test]
async fn an_allow_rule_on_the_way_allows_nothing() {
    let chains = Chains::new();
    for tool in ["write", "apply_patch"] {
        let rules = [private(Effect::Allow, tool)];
        let decision = chains.decide(&rules, tool, arguments(tool, "chain")).await;
        assert_eq!(decision.effect, Effect::Ask, "{tool}: {decision}");
        assert_eq!(decision.matched_rule(), None, "{tool}");
    }
}

#[tokio::test]
async fn a_walk_leaves_out_a_link_that_passes_through_a_denied_path() {
    let chains = Chains::new();
    let root = chains.paths.workspace();
    for (tool, ruled) in [("glob", "glob"), ("lsp", "read"), ("lsp", "lsp")] {
        let info = ToolInfo::new(tool).read_only().path_arg("path");
        let args = json!({"path": root});
        let walk = |rules: &[Rule]| {
            let matcher = Arc::new(chains.matcher(rules));
            WalkPolicy {
                also_read: tool == "lsp",
                paths: Arc::clone(&chains.paths),
                decision: matcher.decide(&info, &args, PermissionMode::Default),
                matcher,
                info: info.clone(),
                args: args.clone(),
            }
        };
        let open = walk(&[]);
        let denied = walk(&[private(Effect::Deny, ruled)]);
        for name in ["chain", "plain", "notes.txt"] {
            assert!(open.allows(&root.join(name)), "{tool} {name}");
            assert_eq!(
                denied.allows(&root.join(name)),
                name != "chain",
                "{tool} {name}"
            );
        }
    }
}

/// For a missing file, `read` and `view_image` suggest only names that they
/// may read, in bypass mode too. A listing leaves out the same files, but not
/// one that a rule for `read` alone denies.
#[tokio::test]
async fn a_suggestion_names_no_file_that_the_rules_keep_from_a_read() {
    let chains = Chains::new();
    let root = chains.dir.path();
    for name in [
        ".env",
        "server.key",
        "server.md",
        "report.log",
        "ledger.log",
        "plan.log",
    ] {
        std::fs::write(root.join(name), "marker\n").unwrap();
    }
    symlink(".env", root.join("door.md")).unwrap();
    symlink("private/out", root.join("trail.md")).unwrap();
    symlink("notes.txt", root.join("guide.md")).unwrap();
    let rule = |effect, path| {
        Rule::new(effect, ToolSelector::glob("*")).with_arg(ArgPattern::workspace_path(path))
    };
    let mut cases = vec![
        // The name of `server.key` is protected.
        ("server.txt", " Did you mean server.md?"),
        // A rule denies `report.log`, and one asks about `ledger.log`.
        ("report.txt", ""),
        ("ledger.txt", ""),
        // A rule for `read` alone denies `plan.log`. `view_image` obeys it too.
        ("plan.txt", ""),
        // `door.md` leads to `.env`, and `trail.md` through `private/`.
        ("door.txt", ""),
        ("trail.txt", ""),
        ("guide.txt", " Did you mean guide.md?"),
    ];
    // Where the disk ignores letter case, this name is the protected file.
    if !root.join(".Env").exists() {
        cases.push((".Env", ""));
    }
    for mode in [PermissionMode::Default, PermissionMode::Bypass] {
        for tool in ["read", "view_image"] {
            let mut turn = Turn::new().tool_call("list", "list", json!({"include_ignored": true}));
            for (path, _) in &cases {
                turn = turn.tool_call(*path, tool, json!({"path": path}));
            }
            let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(root).unwrap());
            let files = Arc::new(FileStateTracker::new());
            let mut agent = agent(
                two_turns(turn, cases.last().unwrap().0),
                vec![
                    Arc::new(ReadTool::new(Arc::clone(&files))),
                    Arc::new(ViewImageTool::new(files)),
                    Arc::new(ListTool::new()),
                ],
                Some(EnvironmentHandle::new(environment)),
            );
            let control = verona_protocol::command::Control::PermissionMode { mode: mode.into() };
            agent.session.set_control(control).unwrap();
            for rule in [
                rule(Effect::Deny, "private/**"),
                rule(Effect::Deny, "report.log"),
                rule(Effect::Ask, "ledger.log"),
                Rule::new(Effect::Deny, ToolSelector::name("read"))
                    .with_arg(ArgPattern::workspace_path("plan.log")),
            ] {
                agent.scheduler.rules.push(Layer::User, rule);
            }
            let outcome = agent.run().await.unwrap();
            let texts: Vec<String> = outcome
                .operations
                .iter()
                .map(|id| recorded(&agent, *id)["content"][0]["text"].clone())
                .map(|text| text.as_str().unwrap().to_owned())
                .collect();
            let (listing, answers) = texts.split_first().unwrap();
            for name in ["server.md", "guide.md", "plan.log"] {
                assert!(listing.contains(name), "{mode:?}: {listing}");
            }
            for name in [
                ".env",
                "server.key",
                "report.log",
                "ledger.log",
                "door.md",
                "trail.md",
            ] {
                assert!(!listing.contains(name), "{mode:?}: {listing}");
            }
            assert_eq!(answers.len(), cases.len());
            for (answer, (path, suggestion)) in answers.iter().zip(&cases) {
                let expected = format!("{path} does not exist.{suggestion}");
                assert_eq!(*answer, expected, "{tool}, {mode:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_change_notice_keeps_quiet_about_a_link_through_a_denied_path() {
    let mut chains = Chains::new();
    let root = chains.dir.path().canonicalize().unwrap();
    for path in ["chain", "plain"] {
        let call = ToolCallBlock::new(path, "read", json!({"path": path}));
        let env = chains.agent.setup.environment.clone().unwrap();
        let context = ToolContext::new(chains.agent.session.next_id()).with_environment(env);
        let result = chains
            .agent
            .setup
            .tools
            .try_call("read", &context, call.arguments.clone())
            .await
            .unwrap();
        chains.agent.observe_local_file(&call, &result);
    }
    chains
        .agent
        .scheduler
        .rules
        .push(Layer::User, private(Effect::Deny, "read"));
    std::fs::write(root.join("notes.txt"), "a longer text\n").unwrap();

    chains.agent.queue_file_changes().await.unwrap();
    let session = &chains.agent.session;
    let queued: Vec<Value> = session
        .state()
        .inbox
        .pending()
        .map(|message| message.received.content_ref)
        .map(|content| crate::controls::read_object(session, content).unwrap())
        .collect();
    // The first is the message the fixture submitted.
    assert_eq!(queued.len(), 2, "{queued:?}");
    assert!(queued[1].to_string().contains("plain"), "{queued:?}");
}

#[tokio::test]
async fn diagnostics_do_not_read_through_a_denied_path() {
    use verona_lsp::diagnostics::{Mode, Settings};

    let mut chains = Chains::new();
    let registry = verona_lsp::registry::Registry::new(std::collections::BTreeMap::new())
        .unwrap()
        .with_diagnostics(Settings {
            mode: Mode::Auto,
            ..Settings::default()
        });
    chains.agent.scheduler.diagnostics =
        crate::diagnostics::DiagnosticFeedback::configured(registry, chains.dir.path()).unwrap();
    let readable = async |path: &str, rules: &[Rule]| {
        chains
            .agent
            .diagnostic_path(
                &json!({"path": path}),
                chains.agent.shared_environment(),
                Some(&chains.paths),
                &chains.matcher(rules),
                PermissionMode::Default,
            )
            .await
            .unwrap()
            .readable()
    };
    let deny = [private(Effect::Deny, "read")];
    assert!(readable("chain", &[]).await);
    assert!(!readable("chain", &deny).await);
    assert!(readable("plain", &deny).await);

    // No rule and no mode shows a file that an ignore file hides.
    let ignore = chains.dir.path().join(".veronaignore");
    for (hidden, chain, plain) in [
        ("private/\n", false, true),
        ("plain\n", true, false),
        ("notes.txt\n", false, false),
    ] {
        std::fs::write(&ignore, hidden).unwrap();
        assert_eq!(readable("chain", &[]).await, chain, "{hidden}");
        assert_eq!(readable("plain", &[]).await, plain, "{hidden}");
    }
}

/// Rules match JSON strings, so a name that is not UTF-8 cannot be held
/// against them, on the way or at the end. macOS has no such names.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_name_that_is_not_utf8_is_refused_at_any_hop() {
    use std::os::unix::ffi::OsStrExt;

    let chains = Chains::new();
    let root = chains.dir.path();
    let raw = Path::new(std::ffi::OsStr::from_bytes(b"raw-\xff"));
    std::fs::create_dir(root.join(raw)).unwrap();
    std::fs::write(root.join(raw).join("file"), "marker\n").unwrap();
    symlink("../notes.txt", root.join(raw).join("out")).unwrap();
    symlink(raw.join("out"), root.join("on-the-way")).unwrap();
    symlink(raw.join("file"), root.join("at-the-end")).unwrap();
    for path in ["on-the-way", "at-the-end"] {
        for (tool, field) in [("read", "path"), ("apply_patch", "patch")] {
            let call = ToolCallBlock::new("call", tool, arguments(tool, path));
            let env = chains.agent.shared_environment();
            let checked = chains
                .agent
                .checked_arguments(
                    &tool_info(&chains.agent.setup.tools, tool, env),
                    &call,
                    &chains.matcher(&[]),
                    Some(&chains.paths),
                    env,
                    PermissionMode::Default,
                )
                .await;
            let refusal = checked.denied.unwrap();
            let reason = format!("{field} does not resolve to a UTF-8 path");
            assert_eq!(refusal.reason(), reason, "{tool} {path}");
            assert_eq!(
                refusal.message(tool),
                format!("{tool} was not run: {reason}"),
                "{tool} {path}"
            );
        }
    }
}

/// The call is refused before its tool runs. The record names the hop, and the
/// model reads the path that it asked for.
#[tokio::test]
async fn a_chain_through_a_guarded_place_is_denied_before_the_tool_runs() {
    let tmp = tempfile::tempdir().unwrap();
    // The policy names canonical paths, which on macOS are under
    // /private/var rather than the /var the temporary directory names.
    let base = tmp.path().canonicalize().unwrap();
    let (root, outside) = (base.join("root"), base.join("outside"));
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(root.join("notes.txt"), "marker\n").unwrap();
    symlink("../notes.txt", root.join(".git/out")).unwrap();
    symlink(".git/out", root.join("git-chain")).unwrap();
    symlink(root.join("notes.txt"), outside.join("back")).unwrap();
    symlink(outside.join("back"), root.join("out-chain")).unwrap();

    let left = format!(
        "{} is outside the workspace",
        outside.join("back").display()
    );
    let protected = format!(
        "write access to {} is refused: it matches protected pattern \"**/.git/**\"",
        root.join(".git/out").display()
    );
    let shown_left = "out-chain follows a symbolic link that leads outside the workspace";
    let shown_protected = "write access to git-chain is refused: it follows a symbolic link to a \
                           path that matches protected pattern \"**/.git/**\"";
    let calls = [
        ("read", "out-chain", Some((shown_left, left.clone()))),
        ("grep", "out-chain", Some((shown_left, left))),
        // Git internals are readable, so a read may pass through them.
        ("read", "git-chain", None),
        ("write", "git-chain", Some((shown_protected, protected))),
    ];
    let mut turn = Turn::new();
    for (n, (tool, path, _)) in calls.iter().enumerate() {
        let mut arguments = arguments(tool, path);
        if *tool == "grep" {
            arguments["pattern"] = "marker".into();
        }
        turn = turn.tool_call(format!("call-{n}"), *tool, arguments);
    }
    let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(&root).unwrap());
    let files = Arc::new(FileStateTracker::new());
    let mut agent = agent(
        two_turns(turn, "call-3"),
        vec![
            Arc::new(ReadTool::new(Arc::clone(&files))),
            Arc::new(GrepTool::new()),
            Arc::new(GlobTool::new()),
            Arc::new(WriteTool::new(files)),
        ],
        Some(EnvironmentHandle::new(environment)),
    );
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.operations.len(), calls.len());
    for (id, (tool, path, reason)) in outcome.operations.iter().zip(&calls) {
        let result = recorded(&agent, *id);
        assert_eq!(
            result["is_error"] == true,
            reason.is_some(),
            "{tool} {path}: {result}"
        );
        if let Some((shown, reason)) = reason {
            assert_eq!(result["denial"], *reason);
            assert_eq!(
                result["content"],
                json!([{"type": "text", "text": format!("Permission denied for {tool}: {shown}")}])
            );
        }
    }
    assert_eq!(
        std::fs::read_to_string(root.join("notes.txt")).unwrap(),
        "marker\n"
    );
    tmp.close().unwrap();
}
