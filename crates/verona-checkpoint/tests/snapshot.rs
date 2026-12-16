//! End-to-end checkpoint tests using only disposable fixture workspaces (#190).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use proptest::prelude::*;
use tempfile::{TempDir, tempdir};
use verona_checkpoint::snapshot::{CheckpointStore, DEFAULT_UNTRACKED_LIMIT, GitCheckpoints};
use verona_tools_fs::ignore::DEFAULT_AGENT_IGNORE_FILE;

fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .expect("run fixture Git");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout)
        .expect("Git fixture output")
        .trim()
        .to_owned()
}

struct Project {
    _tmp: TempDir,
    root: PathBuf,
    data: PathBuf,
}

impl Project {
    fn new() -> Self {
        let tmp = tempdir().expect("fixture parent");
        let root = tmp.path().join("example checkout");
        let data = tmp.path().join("app data");
        fs::create_dir(&root).expect("fixture workspace");
        fs::create_dir(&data).expect("fixture data");
        Self {
            _tmp: tmp,
            root,
            data,
        }
    }

    fn store(&self) -> GitCheckpoints {
        GitCheckpoints::open(&self.root, &self.data).expect("checkpoint store")
    }

    fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(path, bytes).expect("fixture bytes");
    }

    fn read(&self, name: &str) -> Vec<u8> {
        fs::read(self.root.join(name)).expect("read fixture bytes")
    }
}

fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for child in fs::read_dir(dir).expect("list fixture directory") {
        let path = child.expect("fixture path").path();
        if path.is_dir() {
            files.extend(contents(&path));
        } else {
            files.insert(path.clone(), fs::read(path).expect("read fixture"));
        }
    }
    files
}

#[test]
fn raw_worktree_edits_round_trip_without_changing_any_project_git_file() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("a", "committed");
    p.write("removed", "ignored by later deletion");
    p.write(".gitattributes", "a text eol=lf\n");
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-m", "initial"]);
    p.write("a", "staged");
    git(&p.root, &["add", "a"]);
    p.write("a", b"working\r\nbytes\r\n");
    p.write("dir/-data\twith\nlines", [0, 1, 255]);
    fs::remove_file(p.root.join("removed")).unwrap();
    let before = contents(&p.root);
    let saved = p.store().snapshot().unwrap();
    assert_eq!(contents(&p.root), before);
    assert_eq!(saved.tree.len(), 40);
    assert_eq!(saved.skipped, Vec::<PathBuf>::new());
    let database = p.data.join("file-checkpoints.git");
    assert_eq!(git(&database, &["cat-file", "-t", &saved.tree]), "tree");
    assert_eq!(git(&database, &["for-each-ref"]), "");
    assert!(!database.join("index").exists());
    p.write("a", "edited");
    p.write("extra", "later");
    p.write("removed", "recreated");
    fs::remove_file(p.root.join("dir/-data\twith\nlines")).unwrap();
    let store = p.store();
    let changed = store.snapshot().unwrap();
    assert_eq!(
        store.changed_paths(&saved, &changed).unwrap(),
        ["a", "dir/-data\twith\nlines", "extra", "removed"].map(PathBuf::from)
    );
    store.restore(&saved).unwrap();
    assert_eq!(contents(&p.root), before);
    assert_eq!(store.snapshot().unwrap(), saved);
    assert_eq!(git(&p.root, &["show", ":a"]), "staged");
    assert_eq!(git(&p.root, &["show", "HEAD:a"]), "committed");
}

#[test]
fn priority_and_size_limit_keep_uncovered_files_out_of_restoration() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("large", "base");
    p.write("tracked-but-excluded", "base");
    p.write(".veronaignore", "build/cache/\ntracked-but-excluded\n");
    p.write(".worktreeinclude", "build/\n");
    p.write(".gitignore", "build/\n*.tmp\n");
    git(&p.root, &["add", "."]);
    p.write("large", "a tracked file larger than the cap");
    p.write("build/kept", "warm");
    p.write("build/cache/skip", "over the limit too");
    p.write("ignored.tmp", "ignore");
    p.write("over", "12345");
    let store = p.store().with_untracked_limit(4);
    let saved = store.snapshot().unwrap();
    assert_eq!(saved.skipped, [PathBuf::from("over")]);
    p.write("large", "x");
    p.write("tracked-but-excluded", "keep");
    p.write("build/kept", "new");
    p.write("build/cache/skip", "z");
    p.write("ignored.tmp", "q");
    p.write("over", "tiny");
    store.restore(&saved).unwrap();
    assert_eq!(p.read("large"), b"a tracked file larger than the cap");
    assert_eq!(p.read("build/kept"), b"warm");
    assert_eq!(p.read("build/cache/skip"), b"z");
    assert_eq!(p.read("tracked-but-excluded"), b"keep");
    assert_eq!(p.read("ignored.tmp"), b"q");
    assert_eq!(p.read("over"), b"tiny");
}

#[test]
fn a_plain_directory_has_an_empty_tree_and_default_ignores() {
    let p = Project::new();
    let store = p.store();
    let empty = store.snapshot().unwrap();
    assert_eq!(
        store.changed_paths(&empty, &empty).unwrap(),
        Vec::<PathBuf>::new()
    );
    p.write(".gitignore", "ignored\n");
    p.write("ignored", "never tracked");
    p.write("doc", "one");
    let oversized = fs::File::create(p.root.join("large")).unwrap();
    oversized.set_len(DEFAULT_UNTRACKED_LIMIT + 1).unwrap();
    let saved = store.snapshot().unwrap();
    assert_eq!(saved.skipped, [PathBuf::from("large")]);
    assert_eq!(
        store.changed_paths(&empty, &saved).unwrap(),
        [".gitignore", "doc"].map(PathBuf::from)
    );
    store.restore(&empty).unwrap();
    assert_eq!(p.read("ignored"), b"never tracked");
    assert!(p.root.join("large").exists());
    assert!(!p.root.join("doc").exists());
    assert!(!p.root.join(".git").exists());
}

#[test]
fn changing_ignore_rules_does_not_delete_previously_excluded_files() {
    let p = Project::new();
    p.write(".gitignore", "cache/\n");
    p.write(".worktreeinclude", "cache/restore\n");
    p.write(".veronaignore", "temporary/\n");
    p.write("cache/saved", "original");
    p.write("temporary/saved", "original");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    p.write(".gitignore", "");
    p.write(".veronaignore", "");
    p.write("cache/restore", "added after checkpoint");
    store.restore(&saved).unwrap();
    assert_eq!(p.read("cache/saved"), b"original");
    assert_eq!(p.read("temporary/saved"), b"original");
    assert!(!p.root.join("cache/restore").exists());
    assert_eq!(store.snapshot().unwrap(), saved);
}

#[test]
fn staging_a_previously_ignored_file_does_not_make_it_a_covered_addition() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write(".gitignore", "*.tmp\n");
    p.write("cache.tmp", "already here");
    p.write("tracked.tmp", "tracked deletion");
    git(&p.root, &["add", "-f", "tracked.tmp"]);
    fs::remove_file(p.root.join("tracked.tmp")).unwrap();
    let saved = p.store().snapshot().unwrap();
    git(&p.root, &["add", "-f", "cache.tmp"]);
    p.write("cache.tmp", "new working copy");
    p.write("tracked.tmp", "covered addition");
    let index = p.read(".git/index");
    p.store().restore(&saved).unwrap();
    assert_eq!(p.read("cache.tmp"), b"new working copy");
    assert!(!p.root.join("tracked.tmp").exists());
    assert_eq!(p.read(".git/index"), index);
}

#[test]
fn exclusions_survive_missing_rules_and_identical_covered_trees() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    let empty = p.store().snapshot().unwrap();
    p.write(".veronaignore", ".veronaignore\nprivate\n");
    p.write(".git/info/exclude", "scratch/\n");
    p.write("private", "local");
    p.write("scratch/old", "local");
    let saved = p.store().snapshot().unwrap();
    assert_eq!(empty.tree, saved.tree);
    assert_ne!(empty.exclusions, saved.exclusions);
    assert_eq!(
        p.store().changed_paths(&empty, &saved).unwrap(),
        Vec::<PathBuf>::new()
    );
    fs::remove_file(p.root.join(".veronaignore")).unwrap();
    fs::remove_file(p.root.join(".git/info/exclude")).unwrap();
    p.write("added", "later");
    let mut missing = saved.clone();
    missing.exclusions = "a".repeat(40);
    assert!(p.store().restore(&missing).is_err());
    assert_eq!(p.read("added"), b"later");
    p.store().restore(&saved).unwrap();
    assert_eq!(p.read("private"), b"local");
    assert_eq!(p.read("scratch/old"), b"local");
    assert!(!p.root.join("added").exists());
    // The same tree captured before those files existed still has its own coverage.
    p.store().restore(&empty).unwrap();
    assert!(!p.root.join("private").exists());
    assert!(!p.root.join("scratch/old").exists());
}

#[cfg(unix)]
#[test]
fn rewriting_an_executable_preserves_its_existing_execute_bits() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new();
    let path = p.root.join("script");
    p.write("script", "original");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let saved = p.store().snapshot().unwrap();
    for mode in [0o755, 0o751, 0o740, 0o700] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        p.write("script", "changed");
        p.store().restore(&saved).unwrap();
        assert_eq!(p.read("script"), b"original");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    fs::remove_file(&path).unwrap();
    p.store().restore(&saved).unwrap();
    assert_eq!(p.read("script"), b"original");
    assert_ne!(fs::metadata(&path).unwrap().permissions().mode() & 0o100, 0);
}

#[test]
fn failures_leave_additions_and_excluded_files_in_place() {
    let p = Project::new();
    assert!(GitCheckpoints::open(&p.root, &p.root).is_err());
    assert!(fs::read_dir(&p.root).unwrap().next().is_none());
    let store = p.store();
    p.write(".veronaignore", "node/keep\n");
    p.write("node", "leaf");
    let saved = store.snapshot().unwrap();
    fs::remove_file(p.root.join("node")).unwrap();
    p.write("node/keep", "private");
    p.write("extra", "new");
    let before = contents(&p.root);
    let mut missing = saved.clone();
    missing.tree = "a".repeat(40);
    assert!(store.restore(&missing).is_err());
    assert!(store.restore(&saved).is_err());
    assert_eq!(contents(&p.root), before);
    fs::remove_file(p.root.join("node/keep")).unwrap();
    p.write("node/nested/file", "new");
    store.restore(&saved).unwrap();
    assert_eq!(p.read("node"), b"leaf");
    assert!(!p.root.join("extra").exists());
}

#[cfg(unix)]
#[test]
fn directory_replacements_never_read_or_write_through_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("nested/inside", "original");
    p.write("executable", "script");
    fs::set_permissions(p.root.join("executable"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("missing", p.root.join("link")).unwrap();
    git(&p.root, &["add", "."]);
    let store = p.store();
    let saved = store.snapshot().unwrap();
    fs::remove_file(p.root.join("nested/inside")).unwrap();
    fs::remove_dir(p.root.join("nested")).unwrap();
    fs::write(p.data.join("inside"), b"external").unwrap();
    symlink(&p.data, p.root.join("nested")).unwrap();
    fs::remove_file(p.root.join("link")).unwrap();
    p.write("link", "temporary");
    fs::set_permissions(p.root.join("executable"), fs::Permissions::from_mode(0o644)).unwrap();
    let changed = store.snapshot().unwrap();
    fs::write(p.data.join("inside"), b"new external").unwrap();
    assert_eq!(store.snapshot().unwrap(), changed);
    store.restore(&saved).unwrap();
    assert_eq!(p.read("nested/inside"), b"original");
    assert_eq!(fs::read(p.data.join("inside")).unwrap(), b"new external");
    assert_eq!(
        fs::read_link(p.root.join("link")).unwrap(),
        Path::new("missing")
    );
    assert_eq!(store.snapshot().unwrap(), saved);
    fs::remove_file(p.root.join("link")).unwrap();
    symlink("missing/", p.root.join("link")).unwrap();
    store.restore(&saved).unwrap();
    assert_eq!(store.snapshot().unwrap(), saved);
}

#[test]
fn linked_worktrees_use_their_own_tracked_paths_and_leave_both_indexes_alone() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("tracked", "initial");
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-m", "fixture"]);
    let linked = p.root.with_file_name("linked");
    git(
        &p.root,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    fs::write(linked.join("tracked"), "unstaged").unwrap();
    fs::write(linked.join("large"), "omitted").unwrap();
    let before = contents(&p.root);
    let link_before = fs::read(linked.join(".git")).unwrap();
    let store = GitCheckpoints::open(&linked, &p.data)
        .unwrap()
        .with_untracked_limit(1);
    let saved = store.snapshot().unwrap();
    assert_eq!(saved.skipped, [PathBuf::from("large")]);
    fs::write(linked.join("tracked"), "later").unwrap();
    store.restore(&saved).unwrap();
    assert_eq!(fs::read(linked.join("tracked")).unwrap(), b"unstaged");
    assert_eq!(fs::read(linked.join(".git")).unwrap(), link_before);
    assert_eq!(contents(&p.root), before);
}

#[test]
fn concurrent_first_captures_share_objects_and_have_independent_indexes() {
    let p = Project::new();
    p.write("folder/doc", "fixed input");
    let barrier = std::sync::Barrier::new(4);
    let snapshots = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    p.store().snapshot().unwrap()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(snapshots.iter().all(|snapshot| *snapshot == snapshots[0]));
    assert!(!p.data.join("file-checkpoints.git/index").exists());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]
    #[test]
    fn binary_restoration_is_idempotent(
        original in prop::collection::vec(any::<u8>(), 0..256),
        replacement in prop::collection::vec(any::<u8>(), 0..256),
    ) {
        let p = Project::new();
        p.write("sample", &original);
        let store = p.store();
        let target = store.snapshot().unwrap();
        p.write("sample", replacement);
        for _ in 0..2 {
            store.restore(&target).unwrap();
            prop_assert_eq!(&p.read("sample"), &original);
        }
        prop_assert_eq!(store.snapshot().unwrap(), target);
    }
}

#[test]
fn only_the_root_agent_ignore_file_excludes_paths() {
    // The file tools honor agent ignore files in every directory and above
    // the workspace. Checkpoints read the one at the root on purpose.
    let p = Project::new();
    let empty = p.store().snapshot().unwrap();
    fs::write(
        p.root.parent().unwrap().join(DEFAULT_AGENT_IGNORE_FILE),
        "outer\n",
    )
    .unwrap();
    p.write(DEFAULT_AGENT_IGNORE_FILE, "secret\n");
    p.write(&format!("sub/{DEFAULT_AGENT_IGNORE_FILE}"), "nested\n");
    for name in ["secret", "sub/secret", "sub/nested", "outer"] {
        p.write(name, "local");
    }
    let saved = p.store().snapshot().unwrap();
    assert_eq!(
        p.store().changed_paths(&empty, &saved).unwrap(),
        [".veronaignore", "outer", "sub/.veronaignore", "sub/nested"].map(PathBuf::from)
    );
}
