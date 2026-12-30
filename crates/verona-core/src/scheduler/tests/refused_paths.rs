//! What the model reads when a path is refused before its tool runs: the path
//! as the tools show it, and not what a link on the way leads to (#1508).

use std::os::unix::fs::symlink;

use verona_lsp::{registry::Registry, symbols::SymbolTool};
use verona_permissions::rule::ArgPattern;

use super::hidden::tools;
use super::*;

/// A workspace next to a directory outside it. `vault/` is hidden.
struct Workspace {
    dir: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
    agent: AgentLoop,
}

impl Workspace {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The policy names canonical paths, which on macOS are under
        // /private/var rather than the /var the temporary directory names.
        let base = dir.path().canonicalize().unwrap();
        let (root, outside) = (base.join("root"), base.join("outside"));
        for path in [root.join("vault"), root.join("docs"), outside.clone()] {
            std::fs::create_dir_all(path).unwrap();
        }
        for path in [
            root.join("plain.txt"),
            root.join("docs/real.key"),
            outside.join("secret.txt"),
        ] {
            std::fs::write(path, "marker\n").unwrap();
        }
        std::fs::write(root.join(".veronaignore"), "vault/\n").unwrap();
        let environment: SharedEnvironment = Arc::new(LocalEnvironment::new(&root).unwrap());
        let agent = agent(
            Script::new(),
            tools(&root, &PathVisibility::default()),
            Some(EnvironmentHandle::new(environment)),
        );
        Self {
            dir,
            root,
            outside,
            agent,
        }
    }

    /// Makes the directory outside the workspace a second root for reads.
    fn add_read_only_root(&mut self) {
        let environment = LocalEnvironment::new(&self.root)
            .unwrap()
            .with_additional_root(&self.outside)
            .unwrap();
        let environment: SharedEnvironment = Arc::new(environment);
        self.agent.setup.environment = Some(EnvironmentHandle::new(environment));
        let paths = PathPolicy::builder(&self.root)
            .allow_root(&self.outside, RootAccess::ReadOnly)
            .build();
        self.agent.scheduler.paths = Some(Arc::new(paths.unwrap()));
    }

    /// What the model reads for a call to `tool` on `path`, and what is
    /// recorded, or `None` when the scheduler lets the call through.
    async fn refusal(&self, tool: &str, path: &str) -> Option<(String, String)> {
        let arguments = match tool {
            "apply_patch" => json!({"patch": format!(
                "*** Begin Patch\n*** Add File: {path}\n+new\n*** End Patch"
            )}),
            "shell" => json!({"command": "pwd", "cwd": path}),
            _ => json!({"path": path}),
        };
        self.refusal_of(tool, arguments).await
    }

    async fn refusal_of(&self, tool: &str, arguments: Value) -> Option<(String, String)> {
        let mode = PermissionMode::Default;
        self.refusal_with(tool, arguments, &RuleSet::new(), mode)
            .await
    }

    async fn refusal_with(
        &self,
        tool: &str,
        arguments: Value,
        rules: &RuleSet,
        mode: PermissionMode,
    ) -> Option<(String, String)> {
        let env = self.agent.shared_environment();
        let paths = self.agent.tool_paths().unwrap().unwrap();
        let checked = self
            .agent
            .checked_arguments(
                &tool_info(&self.agent.setup.tools, tool, env),
                &ToolCallBlock::new("call", tool, arguments),
                &Matcher::new(rules, PathBases::new(&self.root)).unwrap(),
                Some(&paths),
                env,
                mode,
            )
            .await;
        // The scheduler refuses for a deny rule after this.
        let refusal = checked.denied.or_else(|| {
            let decision = &checked.decision;
            (decision.effect == Effect::Deny).then(|| Refusal::permission(decision.explanation()))
        })?;
        Some((refusal.message(tool), refusal.reason().to_owned()))
    }

    /// What the model reads for a call that is refused or that its tool answers
    /// with an error.
    async fn answer(
        &self,
        tool: &str,
        path: &str,
        rules: &RuleSet,
        mode: PermissionMode,
    ) -> String {
        let arguments = match tool {
            "glob" | "grep" => json!({"path": path, "pattern": "marker"}),
            _ => json!({"path": path}),
        };
        let refusal = self
            .refusal_with(tool, arguments.clone(), rules, mode)
            .await;
        if let Some((text, _)) = refusal {
            return text;
        }
        let context = ToolContext::new(self.agent.session.next_id())
            .with_environment(self.agent.setup.environment.clone().unwrap());
        let result = self.agent.setup.tools.call(tool, &context, arguments).await;
        assert!(result.is_error, "{tool} {path}");
        result.joined_text()
    }

    async fn message(&self, tool: &str, path: &str) -> String {
        let refusal = self.refusal(tool, path).await;
        refusal.unwrap_or_else(|| panic!("{tool} {path}")).0
    }
}

const PROTECTED: &str = "it matches protected pattern";
const LEADS_TO_PROTECTED: &str =
    "it follows a symbolic link to a path that matches protected pattern";

#[tokio::test]
async fn the_model_reads_the_display_path_and_the_record_keeps_the_whole_one() {
    let ws = Workspace::new();
    let (root, outside) = (ws.root.display(), ws.outside.display());
    symlink(&ws.outside, ws.root.join("out")).unwrap();
    symlink("docs/real.key", ws.root.join("door")).unwrap();
    symlink("loop", ws.root.join("loop")).unwrap();
    let not_a_directory = std::io::Error::from_raw_os_error(20);
    let above = ws.dir.path().canonicalize().unwrap();
    let above = above.display();
    for (tool, path, text, reason) in [
        // The path that the call names.
        (
            "read",
            "docs/../.env",
            format!("Permission denied for read: read access to .env is refused: {PROTECTED} \"**/.env\""),
            format!("read access to {root}/.env is refused: {PROTECTED} \"**/.env\""),
        ),
        (
            "write",
            ".git/config",
            format!("Permission denied for write: write access to .git/config is refused: {PROTECTED} \"**/.git/**\""),
            format!("write access to {root}/.git/config is refused: {PROTECTED} \"**/.git/**\""),
        ),
        (
            "apply_patch",
            "./docs/new.key",
            format!("Permission denied for apply_patch: write access to docs/new.key is refused: {PROTECTED} \"**/*.key\""),
            format!("write access to {root}/docs/new.key is refused: {PROTECTED} \"**/*.key\""),
        ),
        (
            "read",
            "plain.txt/x",
            format!("read was not run: cannot resolve plain.txt/x: {not_a_directory}"),
            format!("cannot resolve {root}/plain.txt/x: {not_a_directory}"),
        ),
        (
            "read",
            "loop",
            "read was not run: loop has too many levels of symbolic links".to_owned(),
            format!("{root}/loop has too many levels of symbolic links"),
        ),
        // A path outside the roots has no shorter name.
        (
            "read",
            "../x.txt",
            format!("Permission denied for read: `{above}/x.txt` is outside the environment's roots"),
            format!("`{above}/x.txt` is outside the environment's roots"),
        ),
        (
            "apply_patch",
            "../x.txt",
            format!("Permission denied for apply_patch: `{above}/x.txt` is outside the environment's roots"),
            format!("`{above}/x.txt` is outside the environment's roots"),
        ),
        (
            "read",
            "",
            "read was not run: invalid path ``: the path is empty".to_owned(),
            "invalid path ``: the path is empty".to_owned(),
        ),
        // Where a link leads is not in the call, so only the record has it.
        (
            "read",
            "out/secret.txt",
            "Permission denied for read: out/secret.txt follows a symbolic link that leads outside the workspace".to_owned(),
            format!("{outside}/secret.txt is outside the workspace"),
        ),
        (
            "shell",
            "out",
            "Permission denied for shell: out follows a symbolic link that leads outside the workspace".to_owned(),
            format!("{outside} is outside the workspace"),
        ),
        (
            "apply_patch",
            "out/new.txt",
            "Permission denied for apply_patch: out/new.txt follows a symbolic link that leads outside the workspace".to_owned(),
            format!("{outside}/new.txt is outside the workspace"),
        ),
        (
            "write",
            "door",
            format!("Permission denied for write: write access to door is refused: {LEADS_TO_PROTECTED} \"**/*.key\""),
            format!("write access to {root}/docs/real.key is refused: {PROTECTED} \"**/*.key\""),
        ),
    ] {
        assert_eq!(
            ws.refusal(tool, path).await,
            Some((text, reason)),
            "{tool} {path}"
        );
    }
}

#[tokio::test]
async fn a_read_only_root_is_named_in_full_only_when_the_call_names_a_path_in_it() {
    let mut ws = Workspace::new();
    let outside = ws.outside.display().to_string();
    symlink(&ws.outside, ws.root.join("out")).unwrap();
    ws.add_read_only_root();
    let reason = format!("{outside}/new.txt is in a read-only root ({outside})");
    assert_eq!(
        ws.refusal("write", &format!("{outside}/new.txt")).await,
        Some((
            format!("Permission denied for write: {reason}"),
            reason.clone()
        ))
    );
    let text = "Permission denied for write: out/new.txt follows a symbolic link that leads \
                into a read-only root";
    assert_eq!(
        ws.refusal("write", "out/new.txt").await,
        Some((text.to_owned(), reason))
    );
}

/// A call that names a path in a read-only root is refused for that, whatever
/// is at the path. Nothing there leads "into" the root.
#[tokio::test]
async fn a_write_in_a_read_only_root_reads_the_same_whatever_is_there() {
    let mut ws = Workspace::new();
    let outside = ws.outside.clone();
    std::fs::write(outside.join(".veronaignore"), "vault/\n").unwrap();
    std::fs::create_dir(outside.join("vault")).unwrap();
    std::fs::create_dir(outside.join("real")).unwrap();
    symlink(outside.join("real"), outside.join("within")).unwrap();
    symlink(ws.root.join("docs"), outside.join("back")).unwrap();
    symlink(ws.dir.path(), outside.join("away")).unwrap();
    symlink("loop", outside.join("loop")).unwrap();
    symlink(ws.dir.path().join("x"), outside.join("vault/link")).unwrap();
    symlink("loop", outside.join("vault/loop")).unwrap();
    ws.add_read_only_root();
    for path in [
        "new.txt",
        "within/new.txt",
        "back/new.txt",
        "away/new.txt",
        "secret.txt/below",
        "loop",
        "vault/nothing",
        "vault/link",
        "vault/loop",
    ] {
        let path = outside.join(path).display().to_string();
        for tool in ["write", "apply_patch"] {
            assert_eq!(
                ws.message(tool, &path).await,
                format!(
                    "Permission denied for {tool}: {path} is in a read-only root ({})",
                    outside.display()
                )
            );
        }
    }
}

/// What can be at a path, for a test that the answer is always the same.
fn put(ws: &Workspace, path: &Path, what: &str) {
    match what {
        "nothing" => {}
        "file" => std::fs::write(path, "marker\n").unwrap(),
        "link to a file" => symlink(ws.root.join("plain.txt"), path).unwrap(),
        "link to nothing" => symlink(ws.root.join("missing"), path).unwrap(),
        "link outside" => symlink(ws.outside.join("secret.txt"), path).unwrap(),
        "link to a protected file" => symlink(ws.root.join("docs/real.key"), path).unwrap(),
        "link to itself" => symlink(path, path).unwrap(),
        "link below a file" => symlink(ws.root.join("plain.txt/x"), path).unwrap(),
        other => panic!("{other}"),
    }
}

/// The path policy looks before the filter does, and what it finds behind a
/// hidden or protected name would show that something is there.
#[tokio::test]
async fn a_refusal_does_not_say_whether_a_hidden_or_protected_file_exists() {
    for (place, asked, expected) in [
        (
            "vault/x",
            "vault/x",
            "`vault/x` is excluded by a .veronaignore file",
        ),
        (
            ".env",
            ".env",
            "access to .env is refused: it matches protected pattern \"**/.env\"",
        ),
        // Both hidden and protected.
        (
            "vault/.env",
            "vault/.env",
            "access to vault/.env is refused: it matches protected pattern \"**/.env\"",
        ),
        // A link that the model may see leads there.
        (
            ".env",
            "door",
            "access to door is refused: it follows a symbolic link to a path that matches protected pattern \"**/.env\"",
        ),
    ] {
        for tool in ["read", "write", "apply_patch"] {
            let mut first: Option<String> = None;
            for what in [
                "nothing",
                "file",
                "link to a file",
                "link to nothing",
                "link outside",
                "link to a protected file",
                "link below a file",
                "link to itself",
            ] {
                let ws = Workspace::new();
                put(&ws, &ws.root.join(place), what);
                if asked != place {
                    symlink(place, ws.root.join(asked)).unwrap();
                }
                let text = ws.message(tool, asked).await;
                assert!(text.starts_with("Permission denied for "), "{text}");
                assert!(text.contains(expected), "{tool} {asked}, {what}: {text}");
                let first = first.get_or_insert_with(|| text.clone());
                assert_eq!(*first, text, "{tool} {asked}, {what}");
            }
        }
    }
}

/// Below a hidden file there can be nothing, which must not show either.
#[tokio::test]
async fn a_path_below_a_hidden_file_reads_as_one_below_nothing() {
    let ws = Workspace::new();
    put(&ws, &ws.root.join("vault/x"), "file");
    for tool in ["read", "write", "apply_patch"] {
        let below_a_file = ws.message(tool, "vault/x/y").await;
        let below_nothing = ws.message(tool, "vault/z/y").await;
        assert_eq!(below_a_file, below_nothing.replace("vault/z", "vault/x"));
    }
}

/// The policy refuses a patch for the first path that it may not touch, and
/// the model reads what it would with nothing at the hidden one.
#[tokio::test]
async fn a_patch_with_a_hidden_link_reads_as_one_without() {
    for (other, expected) in [
        ("vault/a", "is excluded by a .veronaignore file"),
        (
            "plain.txt/x",
            "`vault/x` is excluded by a .veronaignore file",
        ),
        // Refused whatever is at the hidden path.
        (
            ".env",
            "access to .env is refused: it matches protected pattern \"**/.env\"",
        ),
    ] {
        for paths in [[other, "vault/x"], ["vault/x", other]] {
            let mut first: Option<String> = None;
            for what in [
                "nothing",
                "file",
                "link outside",
                "link to a protected file",
                "link below a file",
                "link to itself",
            ] {
                let ws = Workspace::new();
                put(&ws, &ws.root.join("vault/x"), what);
                let [one, two] = paths;
                let patch = format!(
                    "*** Begin Patch\n*** Add File: {one}\n+a\n*** Add File: {two}\n+x\n\
                     *** End Patch"
                );
                let refusal = ws.refusal_of("apply_patch", json!({"patch": patch})).await;
                let text = refusal.unwrap().0;
                let first = first.get_or_insert_with(|| text.clone());
                assert_eq!(*first, text, "{paths:?}, {what}");
                assert!(text.contains(expected), "{paths:?}, {what}: {text}");
            }
        }
    }
}

/// The filter has other words for a loop. They replace the policy's words
/// neither for the loop itself nor for another path in the same patch.
#[tokio::test]
async fn a_visible_loop_keeps_the_words_of_the_policy() {
    let ws = Workspace::new();
    symlink("loop", ws.root.join("loop")).unwrap();
    symlink("loop", ws.root.join("near")).unwrap();
    for path in ["loop", "near", "loop/x"] {
        for tool in ["read", "write", "apply_patch"] {
            let words = format!("{path} has too many levels of symbolic links");
            assert_eq!(
                ws.refusal(tool, path).await,
                Some((
                    format!("{tool} was not run: {words}"),
                    format!("{}/{words}", ws.root.display())
                )),
                "{tool} {path}"
            );
        }
    }

    // Next to a loop, the words do not show what is at a hidden or protected
    // path either.
    let leads_to_env = format!("access to door is refused: {LEADS_TO_PROTECTED} \"**/.env\"");
    for (place, paths, expected) in [
        ("vault/x", ["vault/x", "loop"], "`vault/x` is excluded by"),
        ("vault/x", ["loop", "vault/x"], "`vault/x` is excluded by"),
        (".env", ["door", "loop"], leads_to_env.as_str()),
        (".env", ["loop", "door"], "loop has too many levels"),
    ] {
        for what in ["nothing", "file", "link outside", "link to itself"] {
            let ws = Workspace::new();
            symlink("loop", ws.root.join("loop")).unwrap();
            symlink(".env", ws.root.join("door")).unwrap();
            put(&ws, &ws.root.join(place), what);
            let [one, two] = paths;
            let patch = format!(
                "*** Begin Patch\n*** Add File: {one}\n+a\n*** Add File: {two}\n+x\n\
                 *** End Patch"
            );
            let refusal = ws.refusal_of("apply_patch", json!({"patch": patch})).await;
            let text = refusal.unwrap().0;
            assert!(text.contains(expected), "{paths:?}, {what}: {text}");
        }
    }
}

/// A path that the policy refuses before a visible loop keeps its own words,
/// as in a patch without the loop.
#[tokio::test]
async fn a_visible_loop_does_not_change_the_words_for_another_path() {
    let ws = Workspace::new();
    symlink("loop", ws.root.join("loop")).unwrap();
    symlink(&ws.outside, ws.root.join("out")).unwrap();
    for path in ["out/new.txt", "plain.txt/x"] {
        let patch = format!(
            "*** Begin Patch\n*** Add File: {path}\n+a\n*** Add File: loop\n+x\n*** End Patch"
        );
        let with_loop = ws.refusal_of("apply_patch", json!({"patch": patch})).await;
        assert_eq!(with_loop, ws.refusal("apply_patch", path).await, "{path}");
    }
}

/// A loop that an unreadable ignore file might hide reads as nothing there.
#[tokio::test]
async fn a_loop_beside_an_unreadable_ignore_file_reads_as_nothing_there() {
    let ws = Workspace::new();
    std::fs::write(ws.root.join("docs/.veronaignore"), b"\xff\n").unwrap();
    put(&ws, &ws.root.join("docs/x"), "link to itself");
    for tool in ["read", "write", "apply_patch"] {
        let text = ws.message(tool, "docs/x").await;
        assert!(text.contains("`docs/x` cannot be checked"), "{text}");
        let nothing = ws.message(tool, "docs/y").await;
        assert_eq!(text, nothing.replace("docs/y", "docs/x"));
    }
}

/// The model reads that a looped path is hidden, and the record keeps the loop.
#[tokio::test]
async fn a_hidden_loop_is_recorded_as_a_loop() {
    let ws = Workspace::new();
    put(&ws, &ws.root.join("vault/x"), "link to itself");
    for tool in ["read", "write", "apply_patch"] {
        let (text, reason) = ws.refusal(tool, "vault/x").await.unwrap();
        let nothing = ws.message(tool, "vault/y").await;
        assert_eq!(text, nothing.replace("vault/y", "vault/x"));
        assert_eq!(
            reason,
            format!(
                "{}/vault/x has too many levels of symbolic links",
                ws.root.display()
            )
        );
    }
}

/// A name that is not UTF-8 is not in the call, so a link has to lead there.
/// macOS has no such names.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hidden_link_to_a_name_that_is_not_utf8_reads_as_nothing() {
    use std::os::unix::ffi::OsStrExt;

    let ws = Workspace::new();
    let raw = std::ffi::OsStr::from_bytes(b"raw-\xff");
    symlink(ws.root.join(raw), ws.root.join("vault/x")).unwrap();
    for (tool, field) in [
        ("read", "path"),
        ("write", "path"),
        ("apply_patch", "patch"),
    ] {
        let (text, reason) = ws.refusal(tool, "vault/x").await.unwrap();
        let nothing = ws.message(tool, "vault/y").await;
        assert_eq!(text, nothing.replace("vault/y", "vault/x"));
        assert_eq!(reason, format!("{field} does not resolve to a UTF-8 path"));
    }
}

/// The tools that read the path they are given, without the ones that ask a
/// language server.
const READING: [&str; 5] = ["read", "view_image", "list", "glob", "grep"];

/// User rules that deny every tool these paths of the workspace.
fn denying(globs: &[&str]) -> RuleSet {
    let mut rules = RuleSet::new();
    for glob in globs {
        let rule = Rule::deny(ToolSelector::glob("*"));
        rules.push(
            Layer::User,
            rule.with_arg(ArgPattern::workspace_path(*glob)),
        );
    }
    rules
}

/// Nothing can be below a file, which must not show for one that the model may
/// not read. The answer is the one that the tool gives for the same path with
/// nothing there, or that the call gets before its tool runs.
#[tokio::test]
async fn a_path_below_a_file_that_may_not_be_read_reads_as_one_with_nothing_there() {
    const MISSING: &str = "does not exist.";
    const DENIED: &str = "deny: matches";
    const HIDDEN: &str = "is excluded by a .veronaignore file";
    const OUTSIDE: &str = "follows a symbolic link that leads outside the workspace";
    let both = ["denied.txt", "denied.txt/**"];
    for (link, file, asked, denied, expected) in [
        (None, ".env", ".env/x", &[][..], MISSING),
        (None, "docs/new.key", "./docs/new.key/x/y", &[], MISSING),
        (
            None,
            "denied.txt",
            "denied.txt/x",
            &["**/denied.txt"],
            MISSING,
        ),
        // The path itself is refused, whatever is there.
        (None, "denied.txt", "denied.txt/x", &both, DENIED),
        (None, "vault/.env", "vault/.env/x", &[], HIDDEN),
        (None, ".ssh", ".ssh/x", &[], PROTECTED),
        // A link on the way, where one of the two names is refused.
        (Some(".env"), ".env", "link/x", &[], MISSING),
        (
            Some("denied.txt"),
            "denied.txt",
            "link/x",
            &["denied.txt"],
            MISSING,
        ),
        (Some("denied.txt"), "denied.txt", "link/x", &both, DENIED),
        (Some("new.txt"), "new.txt", "link/x", &["link"], MISSING),
        (
            Some("../outside/.env"),
            "../outside/.env",
            "link/x",
            &[],
            OUTSIDE,
        ),
        (
            Some("../outside/new.txt"),
            "../outside/new.txt",
            "link/x",
            &[],
            OUTSIDE,
        ),
    ] {
        let rules = denying(denied);
        for mode in [PermissionMode::Default, PermissionMode::Bypass] {
            for tool in READING {
                let mut answers = Vec::new();
                for what in ["nothing", "file"] {
                    let ws = Workspace::new();
                    if let Some(target) = link {
                        symlink(target, ws.root.join("link")).unwrap();
                    }
                    put(&ws, &ws.root.join(file), what);
                    answers.push(ws.answer(tool, asked, &rules, mode).await);
                }
                let case = format!("{tool} {asked}, {file}, {denied:?}, {mode:?}");
                assert!(answers[0].contains(expected), "{case}: {}", answers[0]);
                assert_eq!(answers[0], answers[1], "{case}");
            }
        }
    }
}

/// A path that the system never looks up reads the same whatever is there.
#[tokio::test]
async fn a_path_that_cannot_be_looked_up_does_not_say_what_is_there() {
    let long = vec!["n".repeat(200); 25].join("/");
    let (rules, mode) = (RuleSet::new(), PermissionMode::Default);
    for (below, expected) in [("a\0b", "NUL byte"), (long.as_str(), "name too long")] {
        for tool in READING {
            let ws = Workspace::new();
            let path = format!(".env/{below}");
            let nothing = ws.answer(tool, &path, &rules, mode).await;
            assert!(nothing.contains(expected), "{tool}: {nothing}");
            put(&ws, &ws.root.join(".env"), "file");
            assert_eq!(ws.answer(tool, &path, &rules, mode).await, nothing);
        }
    }
}

/// macOS has no such names.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_path_below_a_file_whose_name_is_not_utf8_reads_as_one_with_nothing_there() {
    use std::os::unix::ffi::OsStrExt;

    let ws = Workspace::new();
    let raw = std::ffi::OsStr::from_bytes(b"\xff.key");
    symlink(raw, ws.root.join("link")).unwrap();
    let nothing = ws.message("read", "link/x").await;
    assert_eq!(
        nothing,
        "read was not run: path does not resolve to a UTF-8 path"
    );
    put(&ws, &ws.root.join(raw), "file");
    assert_eq!(ws.message("read", "link/x").await, nothing);
}

/// `lsp` looks for the file only when a language server handles its name.
#[tokio::test]
async fn a_query_below_a_protected_file_reads_as_one_with_nothing_there() {
    let ws = Workspace::new();
    let servers = json!({"fixture": {"command": "/missing", "languages": {"example": ["sym"]}}});
    let servers = Registry::new(serde_json::from_value(servers).unwrap()).unwrap();
    let tool = SymbolTool::new(servers, &ws.root).unwrap();
    let arguments = json!({"path": ".env/x.sym", "operation": "document_symbols"});
    let checked = PathPolicy::new(&ws.root)
        .unwrap()
        .check(Path::new(".env/x.sym"), Access::Read)
        .unwrap();
    let context = ToolContext::new(ws.agent.session.next_id())
        .with_environment(EnvironmentHandle::new(AuthorizedFile::new(checked)))
        .with_read_filter(Arc::new(EveryPath));
    let result = tool.call(&context, arguments.clone()).await;
    let nothing = result.unwrap_err().into_result().joined_text();

    put(&ws, &ws.root.join(".env"), "file");
    let refusal = ws.refusal_of("lsp", arguments).await;
    assert_eq!(refusal.unwrap().0, nothing);
}

#[derive(Debug)]
struct EveryPath;

impl ReadPathFilter for EveryPath {
    fn allows(&self, _: &Path) -> bool {
        true
    }
}

/// The record says why the call was refused. A write keeps the policy's words,
/// and so does a read below a file that the model may read.
#[tokio::test]
async fn only_the_words_for_a_read_below_a_refused_file_change() {
    let ws = Workspace::new();
    for file in [".env", ".env.example", "denied.txt"] {
        put(&ws, &ws.root.join(file), "file");
    }
    symlink(".env", ws.root.join("link")).unwrap();
    symlink("plain.txt", ws.root.join("near")).unwrap();
    let rules = denying(&["denied.txt"]);
    let not_a_directory = std::io::Error::from_raw_os_error(20);
    for (path, changes) in [
        (".env/x", true),
        ("link/x", true),
        ("denied.txt/x", true),
        ("plain.txt/x", false),
        ("near/x", false),
        // A template is exempt from protection.
        (".env.example/x", false),
    ] {
        for mode in [PermissionMode::Default, PermissionMode::Bypass] {
            for tool in ["read", "write"] {
                let arguments = json!({"path": path});
                let refusal = ws.refusal_with(tool, arguments, &rules, mode).await;
                let text = if changes && tool == "read" {
                    format!("{path} does not exist.")
                } else {
                    format!("{tool} was not run: cannot resolve {path}: {not_a_directory}")
                };
                let root = ws.root.display();
                let reason = format!("cannot resolve {root}/{path}: {not_a_directory}");
                assert_eq!(refusal, Some((text, reason)), "{tool} {path}, {mode:?}");
            }
        }
    }
}

/// The words come from the registered tool, not from its name.
#[tokio::test]
async fn a_host_tool_named_like_a_built_in_one_does_not_get_its_words() {
    let mut ws = Workspace::new();
    put(&ws, &ws.root.join(".env"), "file");
    let not_a_directory = std::io::Error::from_raw_os_error(20);
    for name in READING.into_iter().chain(["lsp"]) {
        let timeline = Arc::new(Timeline::default());
        let registry = Arc::make_mut(&mut ws.agent.setup.tools);
        let meta = *registry.unregister(name).unwrap().meta();
        registry
            .register(
                ToolOrigin::Builtin,
                Arc::new(Probe {
                    meta,
                    name,
                    timeline,
                }),
            )
            .unwrap();
        assert_eq!(
            ws.message(name, ".env/x").await,
            format!("{name} was not run: cannot resolve .env/x: {not_a_directory}")
        );
    }
}

/// macOS volumes ignore letter case by default, and so do the protected
/// patterns there. Elsewhere `.ENV` is another file, which nothing protects.
#[tokio::test]
async fn another_letter_case_of_a_protected_file_reads_as_nothing_there() {
    let ws = Workspace::new();
    put(&ws, &ws.root.join(".env"), "file");
    let (rules, mode) = (RuleSet::new(), PermissionMode::Default);
    let answer = ws.answer("read", ".ENV/x", &rules, mode).await;
    assert_eq!(answer, ".ENV/x does not exist.");
}

/// An attached named mode uses the preserved reader's path filter, refusal
/// words and the read policy even when the named mode has its own allow.
#[tokio::test]
async fn a_named_mode_keeps_the_readers_protected_file_policy() {
    use crate::prepare::tools::tests::{TOOL, frozen, install_read_modes};

    let mut ws = Workspace::new();
    put(&ws, &ws.root.join(".env"), "file");
    symlink(".env", ws.root.join("link")).unwrap();
    let registry = Arc::make_mut(&mut ws.agent.setup.tools);
    let input = &registry.get("read").unwrap().definition().input_schema;
    let capture = frozen(&TOOL.replace("args.json", &input.to_string()));
    install_read_modes(registry, &capture).unwrap();
    let mut rules = RuleSet::new().with(
        Layer::User,
        Rule::deny(ToolSelector::name("read")).with_arg(ArgPattern::workspace_path("plain.txt")),
    );
    rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("read.matches")),
    );
    for mode in [PermissionMode::Default, PermissionMode::Bypass] {
        for path in [".env/x", "link/x", "plain.txt/x"] {
            let args = json!({"path":path});
            let bare = ws
                .refusal_with("read", args.clone(), &rules, mode)
                .await
                .unwrap();
            let named = ws
                .refusal_with("read.matches", args, &rules, mode)
                .await
                .unwrap();
            assert_eq!(named, bare);
            assert_eq!(named.0, format!("{path} does not exist."));
        }
        let denied = ws
            .refusal_with("read.matches", json!({"path":"plain.txt"}), &rules, mode)
            .await
            .unwrap();
        assert!(denied.0.contains("deny: matches"));
    }
}
