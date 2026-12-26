//! What the model reads when a path is refused before its tool runs: the path
//! as the tools show it, and not what a link on the way leads to (#1508).

use std::os::unix::fs::symlink;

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
        let env = self.agent.shared_environment();
        let paths = self.agent.tool_paths().unwrap().unwrap();
        let checked = self
            .agent
            .checked_arguments(
                &tool_info(&self.agent.setup.tools, tool, env),
                &ToolCallBlock::new("call", tool, arguments),
                &Matcher::new(&RuleSet::new(), PathBases::default()).unwrap(),
                Some(&paths),
                env,
                PermissionMode::Default,
            )
            .await;
        let refusal = checked.denied?;
        Some((refusal.message(tool), refusal.reason().to_owned()))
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
