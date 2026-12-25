//! End-to-end checkpoint tests using only disposable fixture workspaces (#190).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests build fixture repositories with the git command, which needs the parent's PATH"
)]

use std::{
    collections::BTreeMap,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use proptest::prelude::*;
use tempfile::{TempDir, tempdir};
use verona_checkpoint::{
    journal::{Evidence, EvidenceError},
    snapshot::{
        CheckpointError, CheckpointPath, CheckpointStore, DEFAULT_UNTRACKED_LIMIT, GitCheckpoints,
        Snapshot,
    },
};
use verona_model::{
    id::{IdGen, ObjectRef, SequentialIdGen},
    refs::EventRef,
    workspace::{Workspace, WorkspaceHistory, WorkspaceRef},
};
use verona_store::objects::{
    MemoryObjectStore, Object, ObjectError, ObjectMeta, ObjectStore, PutOutcome,
};
use verona_types::{Blake3Digest, IgnoreFileName, MediaType, NormalizedPath, error::ErrorChain};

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
    let tree = saved.tree.to_string();
    assert_eq!(tree.len(), 40);
    assert_eq!(saved.skipped, Vec::<PathBuf>::new());
    let database = p.data.join("file-checkpoints.git");
    assert_eq!(git(&database, &["cat-file", "-t", &tree]), "tree");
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
    missing.exclusions = "a".repeat(40).parse().unwrap();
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
fn overlapping_directories_are_refused_before_anything_is_written() {
    let p = Project::new();
    // The database would be inside the workspace.
    let inside = GitCheckpoints::open(&p.root, &p.root);
    assert!(matches!(inside, Err(CheckpointError::Overlap)));
    assert!(fs::read_dir(&p.root).unwrap().next().is_none());
    // The workspace is inside the database.
    let nested = p.data.join("file-checkpoints.git/checkout");
    fs::create_dir_all(&nested).unwrap();
    let around = GitCheckpoints::open(&nested, &p.data);
    assert!(matches!(around, Err(CheckpointError::Overlap)));
    assert!(fs::read_dir(&nested).unwrap().next().is_none());
}

#[test]
fn a_failed_file_operation_keeps_its_cause() {
    fn missing(error: &CheckpointError) -> bool {
        error
            .source()
            .and_then(|cause| cause.downcast_ref::<io::Error>())
            .is_some_and(|cause| cause.kind() == io::ErrorKind::NotFound)
    }

    let p = Project::new();
    let absent = p.root.join("absent");
    let error = GitCheckpoints::open(&absent, &p.data).unwrap_err();
    assert!(matches!(error, CheckpointError::Workspace(_)), "{error:?}");
    assert!(missing(&error), "{error:?}");
    let error = GitCheckpoints::open(&p.root, &absent).unwrap_err();
    assert!(
        matches!(error, CheckpointError::DataDirectory(_)),
        "{error:?}"
    );
    assert!(missing(&error), "{error:?}");
    // Each message describes its own layer, so the chain has the cause once.
    let chain = ErrorChain::new(&error).to_string();
    let cause = error.source().unwrap().to_string();
    assert_eq!(chain, format!("opening checkpoint data directory: {cause}"));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("nowhere", p.data.join("file-checkpoints.git")).unwrap();
        let error = GitCheckpoints::open(&p.root, &p.data).unwrap_err();
        assert!(matches!(error, CheckpointError::Io(_)), "{error:?}");
        assert!(missing(&error), "{error:?}");
    }
}

#[test]
fn failures_leave_additions_and_excluded_files_in_place() {
    let p = Project::new();
    let store = p.store();
    p.write(".veronaignore", "node/keep\n");
    p.write("node", "leaf");
    let saved = store.snapshot().unwrap();
    fs::remove_file(p.root.join("node")).unwrap();
    p.write("node/keep", "private");
    p.write("extra", "new");
    let before = contents(&p.root);
    let mut missing = saved.clone();
    missing.tree = "a".repeat(40).parse().unwrap();
    let error = store.restore(&missing).unwrap_err();
    assert!(matches!(error, CheckpointError::Objects(_)), "{error:?}");
    let error = store.restore(&saved).unwrap_err();
    assert!(
        matches!(&error, CheckpointError::Obstructed { path } if path == Path::new("node/keep")),
        "{error:?}"
    );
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

/// The ids that Git gives a tree and a blob with nothing in them.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

#[test]
fn utf8_skipped_names_keep_their_original_json() {
    let saved = Snapshot {
        tree: EMPTY_TREE.parse().unwrap(),
        skipped: ["large", "dir/résumé.pdf"]
            .map(|name| CheckpointPath::new(name).unwrap())
            .to_vec(),
        exclusions: EMPTY_BLOB.parse().unwrap(),
    };
    // Descriptors recorded before names gained a byte form read the same.
    let json = concat!(
        r#"{"tree":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","#,
        r#""skipped":["large","dir/résumé.pdf"],"#,
        r#""exclusions":"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"}"#,
    );
    assert_eq!(serde_json::to_string(&saved).unwrap(), json);
    assert_eq!(serde_json::from_str::<Snapshot>(json).unwrap(), saved);
}

/// These bytes are from before #783, when both ids were strings and each mode a
/// number. Stored descriptors must keep them, and still restore.
#[cfg(unix)]
#[test]
fn a_capture_keeps_the_stored_bytes_of_earlier_versions() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let p = Project::new();
    p.write(".veronaignore", "private\n");
    p.write("private", "local");
    p.write("dir/plain", "plain\n");
    p.write("script", "#!/bin/sh\n");
    p.write("large", vec![b'x'; 65]);
    let script = p.root.join("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("dir/plain", p.root.join("link")).unwrap();
    let json = concat!(
        r#"{"tree":"5d10a28cdfda204e70f4778a65a0ba9f4dfaee56","#,
        r#""skipped":["large"],"#,
        r#""exclusions":"f5966a41762764bf8d4afaf8c3a274c7f9c8f498"}"#,
    );
    let store = p.store().with_untracked_limit(64);
    let saved = store.snapshot().unwrap();
    assert_eq!(serde_json::to_string(&saved).unwrap(), json);

    let stored: Snapshot = serde_json::from_str(json).unwrap();
    assert_eq!(stored, saved);
    assert_eq!(serde_json::to_string(&stored).unwrap(), json);
    for name in ["dir/plain", "script", "link"] {
        fs::remove_file(p.root.join(name)).unwrap();
    }
    p.write("link", "a file now");
    store.restore(&stored).unwrap();
    assert_eq!(p.read("dir/plain"), b"plain\n");
    assert_eq!(p.read("script"), b"#!/bin/sh\n");
    let mode = fs::metadata(&script).unwrap().permissions().mode();
    assert_eq!(mode & 0o100, 0o100);
    let link = fs::read_link(p.root.join("link")).unwrap();
    assert_eq!(link, Path::new("dir/plain"));
}

#[test]
fn skipped_names_accept_only_well_formed_bytes() {
    let read = |skipped: &str| {
        serde_json::from_str::<Snapshot>(&format!(
            r#"{{"tree":"{EMPTY_TREE}","skipped":[{skipped}],"exclusions":"{EMPTY_BLOB}"}}"#
        ))
        .map(|snapshot| snapshot.skipped)
    };
    assert_eq!(
        read(r#"{"bytes":"6c61726765"}"#).unwrap(),
        [PathBuf::from("large")]
    );
    for malformed in [
        r#"{"bytes":""}"#,
        r#"{"bytes":"6"}"#,
        r#"{"bytes":"6C"}"#,
        r#"{"bytes":"+f"}"#,
        r#"{"bytes":"zz"}"#,
        r#"{"bytes":"6c","text":"l"}"#,
        r#"{"bytes":[108]}"#,
        "{}",
        "108",
        "null",
    ] {
        assert!(read(malformed).is_err(), "{malformed}");
    }
}

#[test]
fn a_stored_snapshot_must_name_git_objects() {
    let read = |tree: &str, exclusions: &str| {
        serde_json::from_str::<Snapshot>(&format!(
            r#"{{"tree":"{tree}","skipped":[],"exclusions":"{exclusions}"}}"#
        ))
    };
    assert!(read(EMPTY_TREE, EMPTY_BLOB).is_ok());
    for (tree, exclusions) in [
        ("main", EMPTY_BLOB),
        (EMPTY_TREE, "main"),
        ("", EMPTY_BLOB),
        (EMPTY_TREE, ""),
    ] {
        let error = read(tree, exclusions).unwrap_err().to_string();
        assert!(
            error.starts_with("expected a full Git object id: "),
            "{tree}, {exclusions}: {error}"
        );
    }
}

#[test]
fn stored_skipped_names_must_stay_inside_the_workspace() {
    let read = |skipped: &str| {
        serde_json::from_str::<Snapshot>(&format!(
            r#"{{"tree":"{EMPTY_TREE}","skipped":[{skipped}],"exclusions":"{EMPTY_BLOB}"}}"#
        ))
    };
    // A restore joins each skipped name onto the workspace root, so a stored
    // descriptor cannot name a path outside it or inside its Git directory.
    for unsafe_name in [
        r#""../x""#,
        r#""a/../../x""#,
        r#""/etc/passwd""#,
        r#""./x""#,
        r#"".git/config""#,
        r#""dir/.GIT/hooks/pre-commit""#,
        r#""""#,
        // `../x` and `.git/config` as raw bytes.
        r#"{"bytes":"2e2e2f78"}"#,
        r#"{"bytes":"2e6769742f636f6e666967"}"#,
    ] {
        let error = read(unsafe_name).expect_err(unsafe_name);
        assert!(
            error.to_string().contains("invalid checkpoint path"),
            "{unsafe_name}: {error}"
        );
    }
    assert!(read(r#"".gitignore""#).is_ok());
    assert!(read(r#""dir/.github/x""#).is_ok());
    for name in ["../x", ".git/config", ""] {
        assert!(CheckpointPath::new(name).is_err(), "{name}");
    }
}

struct Unavailable;

/// An error type of another store, which no variant of [`CheckpointError`]
/// describes.
#[derive(Debug, thiserror::Error)]
#[error("listing workspace files")]
struct ListingError {
    source: io::Error,
}

impl CheckpointStore for Unavailable {
    fn root(&self) -> &Path {
        Path::new("/")
    }

    fn snapshot(&self) -> Result<Snapshot, CheckpointError> {
        Err(CheckpointError::Backend(Box::new(ListingError {
            source: io::Error::other("device not ready"),
        })))
    }

    fn changed_paths(
        &self,
        _: &Snapshot,
        _: &Snapshot,
    ) -> Result<Vec<CheckpointPath>, CheckpointError> {
        Err(CheckpointError::Backend("no snapshots to compare".into()))
    }

    fn restore(&self, _: &Snapshot) -> Result<(), CheckpointError> {
        Err(CheckpointError::Backend("no snapshots to restore".into()))
    }
}

#[test]
fn a_failed_capture_keeps_its_cause_and_records_nothing() {
    let ids = SequentialIdGen::new();
    let objects = MemoryObjectStore::new();
    let history = WorkspaceHistory::default();
    let mut evidence = Evidence::new(&Unavailable, &objects, &history, ids.next_id(), &everything);
    let at = EventRef {
        session_id: ids.next_id(),
        event_id: ids.next_id(),
    };
    assert!(evidence.capture_error().is_none());
    assert_eq!(evidence.capture(at), None);
    let error = evidence.capture_error().expect("capture error");
    assert_eq!(
        ErrorChain::new(error).to_string(),
        "listing workspace files: device not ready"
    );
    assert!(objects.is_empty());
}

/// An object store that loses what it is given.
#[derive(Default)]
struct Losing(MemoryObjectStore);

impl ObjectStore for Losing {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        self.0.put(media_type, bytes)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        Err(ObjectError::NotFound(*digest))
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        Err(ObjectError::NotFound(*digest))
    }

    fn exists(&self, _: &Blake3Digest) -> Result<bool, ObjectError> {
        Ok(false)
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "it stands in for a filter that can fail"
)]
const fn everything(_: &CheckpointPath) -> Result<bool, EvidenceError> {
    Ok(true)
}

fn boundary(ids: &SequentialIdGen) -> EventRef {
    EventRef {
        session_id: ids.next_id(),
        event_id: ids.next_id(),
    }
}

/// `Workspace` can say only that the paths are missing, so the host asks for
/// the cause (#791).
#[test]
fn a_missing_path_list_keeps_the_first_cause() {
    let ids = SequentialIdGen::new();
    let (kept, lost) = (MemoryObjectStore::new(), Losing::default());
    let history = WorkspaceHistory::default();
    let p = Project::new();
    p.write("large.bin", "over the limit");
    let store = p.store().with_untracked_limit(8);

    let mut read = Evidence::new(&store, &kept, &history, ids.next_id(), &everything);
    let captured = read.capture(boundary(&ids)).expect("captured workspace");
    assert_eq!(
        read.skipped_paths(&captured),
        Some(vec!["large.bin".into()])
    );
    assert!(read.paths_error().is_none());

    let mut read = Evidence::new(&store, &lost, &history, ids.next_id(), &everything);
    let captured = read.capture(boundary(&ids)).expect("captured workspace");
    assert_eq!(read.skipped_paths(&captured), None);
    let error = read.paths_error().expect("missing object");
    assert!(
        matches!(error, EvidenceError::Read(ObjectError::NotFound(_))),
        "{error:?}"
    );

    let mut compared = Evidence::new(&store, &lost, &history, ids.next_id(), &everything);
    let captured = compared
        .capture(boundary(&ids))
        .expect("captured workspace");
    let unrecorded = WorkspaceRef {
        id: ids.next_id(),
        kind: "git_tree".into(),
        reference: "tree".into(),
        skipped_ref: None,
        taken_at: boundary(&ids),
    };
    assert_eq!(compared.changed_paths(&unrecorded, &unrecorded), None);
    assert_eq!(compared.skipped_paths(&captured), None);
    let error = compared.paths_error().expect("missing descriptor");
    assert!(matches!(error, EvidenceError::Unavailable), "{error:?}");
}

/// An object store in which one Git object id of each snapshot is damaged.
struct Damaged {
    objects: MemoryObjectStore,
    id: String,
}

impl ObjectStore for Damaged {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        self.objects.put(media_type, bytes)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        let mut object = self.objects.get(digest)?;
        let text = String::from_utf8_lossy(&object.bytes).into_owned();
        assert!(text.contains(&self.id), "{text}");
        object.bytes = text.replace(&self.id, "main").into_bytes();
        Ok(object)
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        self.objects.meta(digest)
    }

    fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
        self.objects.exists(digest)
    }
}

/// The descriptor fails when it is read, whichever of its ids is damaged
/// (#783).
#[test]
fn a_descriptor_with_a_damaged_id_cannot_be_decoded() {
    let ids = SequentialIdGen::new();
    let history = WorkspaceHistory::default();
    let p = Project::new();
    p.write("file", "content");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    for id in [saved.tree, saved.exclusions] {
        let objects = Damaged {
            objects: MemoryObjectStore::new(),
            id: id.to_string(),
        };
        let mut read = Evidence::new(&store, &objects, &history, ids.next_id(), &everything);
        let captured = read.capture(boundary(&ids)).expect("captured workspace");
        assert_eq!(read.skipped_paths(&captured), None);
        let error = read.paths_error().expect("damaged descriptor");
        assert!(matches!(error, EvidenceError::Encoding(_)), "{error:?}");
    }
}

/// Both lists go into a notice for the model (#1374). One path that nobody can
/// judge makes the list unavailable, because leaving it out would hide a change
/// that the model may see.
#[test]
fn the_path_lists_hold_only_what_the_model_may_see() {
    let ids = SequentialIdGen::new();
    let objects = MemoryObjectStore::new();
    let p = Project::new();
    p.write("large.bin", "over the limit");
    p.write("secret.bin", "over the limit");
    let store = p.store().with_untracked_limit(8);
    let history = WorkspaceHistory::default();
    let hide = |path: &CheckpointPath| match path.to_str() {
        Some("unclear.bin") => Err(EvidenceError::IgnoreFile {
            file: "rules".into(),
            problem: "it is a directory".into(),
        }),
        name => Ok(name != Some("secret.bin")),
    };
    let mut evidence = Evidence::new(&store, &objects, &history, ids.next_id(), &hide);
    let captured = evidence
        .capture(boundary(&ids))
        .expect("captured workspace");
    // A person can still read every name.
    assert_eq!(
        captured.skipped_ref,
        Some(ObjectRef::of(br#"["large.bin","secret.bin"]"#))
    );
    assert_eq!(
        evidence.skipped_paths(&captured),
        Some(vec!["large.bin".into()])
    );
    assert!(evidence.paths_error().is_none());

    p.write("unclear.bin", "over the limit");
    let mut evidence = Evidence::new(&store, &objects, &history, ids.next_id(), &hide);
    let captured = evidence
        .capture(boundary(&ids))
        .expect("captured workspace");
    assert_eq!(evidence.skipped_paths(&captured), None);
    let error = evidence.paths_error().expect("unreadable ignore file");
    assert_eq!(
        ErrorChain::new(error).to_string(),
        "reading the ignore file `rules`: it is a directory"
    );
}

// macOS file systems reject names that are not UTF-8.
#[cfg(target_os = "linux")]
mod non_utf8 {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    use serde_json::json;
    use verona_checkpoint::journal;
    use verona_model::{
        apply::{Event, Payload, apply_event},
        epoch::{Epoch, EpochReason},
        id::{EventId, Seq, SessionId},
        refs::{ActorRef, Timestamp},
        session::SessionCreated,
        state::SessionState,
        workspace::WorkspaceRefRecorded,
    };

    use super::*;

    const BIG: &[u8] = b"big\xff.bin";

    fn name(bytes: &[u8]) -> PathBuf {
        PathBuf::from(OsStr::from_bytes(bytes))
    }

    /// A minimal session journal that records workspace observations.
    struct Journal {
        ids: SequentialIdGen,
        id: SessionId,
        seq: u64,
        state: SessionState,
    }

    impl Journal {
        fn new() -> Self {
            let ids = SequentialIdGen::new();
            let id = ids.next_id();
            let mut journal = Self {
                ids,
                id,
                seq: 0,
                state: SessionState::default(),
            };
            let created = journal.ids.next_id();
            journal.push(created, Payload::SessionCreated(SessionCreated {}));
            let started = journal.ids.next_id();
            let epoch = Epoch {
                id: journal.ids.next_id(),
                session_id: id,
                preamble_ref: ObjectRef::of(b"preamble"),
                reason: EpochReason::SessionStart,
                rebuilt_from: None,
                defined_by: journal.at(started),
            };
            journal.push(started, Payload::EpochStarted(epoch));
            journal
        }

        const fn at(&self, event_id: EventId) -> EventRef {
            EventRef {
                session_id: self.id,
                event_id,
            }
        }

        fn push(&mut self, id: EventId, data: Payload) {
            self.seq += 1;
            let event = Event {
                id,
                session_id: self.id,
                seq: Seq::new(self.seq),
                recorded_at: Timestamp::from_millis(0),
                occurred_at: None,
                schema_version: data.current_schema_version(),
                kind: data.kind(),
                actor: ActorRef::Harness,
                caused_by: Vec::new(),
                attribution: None,
                command_id: None,
                data,
                unknown_fields: serde_json::Map::new(),
            };
            apply_event(&mut self.state, &event).expect("apply fixture event");
        }

        fn observe(
            &mut self,
            files: &dyn CheckpointStore,
            objects: &dyn ObjectStore,
        ) -> WorkspaceRef {
            let event = self.ids.next_id();
            let mut evidence = Evidence::new(
                files,
                objects,
                &self.state.workspace,
                self.ids.next_id(),
                &everything,
            );
            let reference = evidence.capture(self.at(event));
            assert!(evidence.capture_error().is_none());
            let reference = reference.expect("captured workspace");
            let snapshot_ref = evidence.descriptor(&reference);
            self.push(
                event,
                Payload::WorkspaceRefRecorded(WorkspaceRefRecorded {
                    checkpoint: None,
                    workspace_ref: Some(reference.clone()),
                    snapshot_ref,
                }),
            );
            reference
        }
    }

    #[test]
    fn a_skipped_name_that_is_not_utf8_round_trips_and_stays_on_restore() {
        let p = Project::new();
        fs::write(p.root.join(name(BIG)), "over the limit").unwrap();
        let store = p.store().with_untracked_limit(8);
        let saved = store.snapshot().unwrap();
        assert_eq!(saved.skipped, [name(BIG)]);
        let json = serde_json::to_vec(&saved).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&json).unwrap()["skipped"],
            json!([{"bytes": "626967ff2e62696e"}])
        );
        let read: Snapshot = serde_json::from_slice(&json).unwrap();
        assert_eq!(read, saved);
        assert_eq!(serde_json::to_vec(&read).unwrap(), json);
        // Below the limit the file is now selected, so only the recorded
        // name keeps the restore from removing it as an addition.
        fs::write(p.root.join(name(BIG)), "tiny").unwrap();
        p.write("added", "later");
        store.restore(&read).unwrap();
        assert_eq!(fs::read(p.root.join(name(BIG))).unwrap(), b"tiny");
        assert!(!p.root.join("added").exists());
    }

    #[test]
    fn evidence_captures_and_compares_names_that_are_not_utf8() {
        let p = Project::new();
        fs::write(p.root.join(name(BIG)), "over the limit").unwrap();
        p.write("large.bin", "also over the limit");
        let store = p.store().with_untracked_limit(8);
        let objects = MemoryObjectStore::new();
        let mut session = Journal::new();
        let before = session.observe(&store, &objects);
        fs::write(p.root.join(name(b"note\xfe.txt")), "new").unwrap();
        p.write("plain.txt", "new");
        let now = session.observe(&store, &objects);
        let evidence = Evidence::new(
            &store,
            &objects,
            &session.state.workspace,
            session.ids.next_id(),
            &everything,
        );
        assert_eq!(
            evidence.changed_paths(&before, &now),
            Some(vec!["note\u{fffd}.txt".to_owned(), "plain.txt".to_owned()])
        );
        // The skipped-path object holds display strings. UTF-8 names keep
        // the bytes that earlier references were recorded with.
        let skipped = now.skipped_ref.expect("skipped paths");
        assert_eq!(before.skipped_ref, Some(skipped));
        assert_eq!(
            skipped,
            ObjectRef::of("[\"big\u{fffd}.bin\",\"large.bin\"]".as_bytes())
        );
        assert_eq!(
            evidence.skipped_paths(&now),
            Some(vec!["big\u{fffd}.bin".to_owned(), "large.bin".to_owned()])
        );
        // The host judges the exact names, since a pattern can match only those.
        let hidden = [name(BIG), name(b"note\xfe.txt")];
        let shown = |path: &CheckpointPath| Ok(!hidden.iter().any(|name| path == name));
        let evidence = Evidence::new(
            &store,
            &objects,
            &session.state.workspace,
            session.ids.next_id(),
            &shown,
        );
        assert_eq!(
            evidence.changed_paths(&before, &now),
            Some(vec!["plain.txt".to_owned()])
        );
        assert_eq!(
            evidence.skipped_paths(&now),
            Some(vec!["large.bin".to_owned()])
        );
        // The descriptor keeps the exact name, so restore leaves it alone.
        fs::write(p.root.join(name(BIG)), "tiny").unwrap();
        journal::restore(&store, &objects, &session.state.workspace, &before).unwrap();
        assert_eq!(fs::read(p.root.join(name(BIG))).unwrap(), b"tiny");
        assert!(!p.root.join(name(b"note\xfe.txt")).exists());
        assert!(!p.root.join("plain.txt").exists());
    }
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
    let name = IgnoreFileName::default();
    fs::write(p.root.parent().unwrap().join(name.as_str()), "outer\n").unwrap();
    p.write(name.as_str(), "secret\n");
    p.write(&format!("sub/{name}"), "nested\n");
    for name in ["secret", "sub/secret", "sub/nested", "outer"] {
        p.write(name, "local");
    }
    let saved = p.store().snapshot().unwrap();
    assert_eq!(
        p.store().changed_paths(&empty, &saved).unwrap(),
        [".veronaignore", "outer", "sub/.veronaignore", "sub/nested"].map(PathBuf::from)
    );
}

/// The names are the host's to choose, and each file counts by itself.
#[test]
fn the_named_ignore_files_exclude_paths_and_no_other_file_does() {
    let p = Project::new();
    let empty = p.store().snapshot().unwrap();
    p.write(".veronaignore", "secret\n");
    p.write(".cache-ignore", "cache\n!secret\n");
    for name in ["secret", "cache", "plain"] {
        p.write(name, "local");
    }
    let captured = |names: &[&str]| {
        let names = names.iter().map(|name| IgnoreFileName::new(*name).unwrap());
        let store = p.store().with_ignore_files(names.collect());
        let saved = store.snapshot().unwrap();
        let mut paths = store.changed_paths(&empty, &saved).unwrap();
        paths.retain(|path| !path.to_string_lossy().starts_with('.'));
        paths
    };
    let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
    assert_eq!(captured(&[]), paths(&["cache", "plain", "secret"]));
    assert_eq!(captured(&[".cache-ignore"]), paths(&["plain", "secret"]));
    // An added file cannot bring back what another one excludes.
    for names in [
        [".veronaignore", ".cache-ignore"],
        [".cache-ignore", ".veronaignore"],
    ] {
        assert_eq!(captured(&names), paths(&["plain"]), "{names:?}");
    }
}

/// A restore leaves alone what either set of names excludes, the one at
/// capture and the one now.
#[test]
fn a_restore_with_other_ignore_files_keeps_what_the_capture_excluded() {
    let p = Project::new();
    p.write(".veronaignore", ".veronaignore\n.other\nkept\n");
    p.write(".other", "also-kept\n");
    p.write("kept", "before");
    p.write("file", "before");
    let saved = p.store().snapshot().unwrap();
    for name in ["kept", "also-kept", "file", "added"] {
        p.write(name, "after");
    }
    let store = p
        .store()
        .with_ignore_files(vec![IgnoreFileName::new(".other").unwrap()]);
    store.restore(&saved).unwrap();
    assert_eq!(p.read("kept"), b"after");
    assert_eq!(p.read("also-kept"), b"after");
    assert_eq!(p.read("file"), b"before");
    assert!(!p.root.join("added").exists());

    // A captured file that is excluded now stops the restore first.
    p.write(".other", "file\n");
    p.write("file", "after");
    p.write("added", "after");
    assert!(store.restore(&saved).is_err());
    assert_eq!(p.read("file"), b"after");
    assert_eq!(p.read("added"), b"after");
}

/// The paths that `store` captures now, without the files that hold patterns.
fn captured(store: &GitCheckpoints, empty: &Snapshot) -> Vec<String> {
    let saved = store.snapshot().unwrap();
    let paths = store.changed_paths(empty, &saved).unwrap();
    let names = paths.iter().map(|path| path.to_str().unwrap().to_owned());
    names.filter(|path| !path.starts_with('.')).collect()
}

/// A checkpoint leaves out what the file tools hide, also when the case or the
/// composition of the name differs, for tracked and untracked files alike.
#[test]
fn patterns_ignore_case_where_the_host_does() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    let empty = p.store().snapshot().unwrap();
    p.write(
        ".veronaignore",
        "Secrets/\n*.PEM\n!Public.pem\n/sub/\u{e9}tude\n[[:upper:]]1\n",
    );
    p.write(".other-ignore", "PRIVATE\n");
    for tracked in ["secrets/tracked", "public.pem"] {
        p.write(tracked, "x");
    }
    git(&p.root, &["add", "."]);
    for name in ["secrets/deep/new", "server.pem", "a1", "private", "plain"] {
        p.write(name, "x");
    }
    p.write("sub/E\u{301}tude", "x");
    let store = p.store().with_ignore_files(vec![
        IgnoreFileName::default(),
        IgnoreFileName::new(".other-ignore").unwrap(),
    ]);
    assert_eq!(
        captured(&store.clone().case_insensitive(true), &empty),
        ["plain", "public.pem"]
    );
    if p.root.join(".VERONAIGNORE").exists() {
        // A volume that ignores case decides what the option leaves open.
        return;
    }
    assert_eq!(
        captured(&store.case_insensitive(false), &empty),
        [
            "a1",
            "plain",
            "private",
            "public.pem",
            "secrets/deep/new",
            "secrets/tracked",
            "server.pem",
            "sub/E\u{301}tude",
        ]
    );
}

/// Folding turns `ß` into `ss`, which is in no range that holds `ß`, and it
/// can turn a range around.
#[test]
fn ignoring_case_captures_nothing_that_the_pattern_excludes_as_written() {
    for (pattern, name) in [
        ("[\u{c0}-\u{df}]*.txt", "\u{df}.txt"),
        ("[\u{c0}-\u{17f}]*.txt", "\u{17f}.txt"),
        ("[!a-z]*.txt", "\u{df}.txt"),
    ] {
        for ignores_case in [false, true] {
            let p = Project::new();
            let store = p.store().case_insensitive(ignores_case);
            let empty = store.snapshot().unwrap();
            p.write(".veronaignore", format!("{pattern}\n"));
            p.write(name, "x");
            p.write("plain", "x");
            assert_eq!(captured(&store, &empty), ["plain"], "{pattern}");
        }
    }
}

/// `[ſ-À]` is the wrong way round, and folding would turn it right.
#[test]
fn an_invalid_pattern_fails_the_capture_and_names_its_line() {
    for ignores_case in [false, true] {
        let p = Project::new();
        p.write(".veronaignore", "fine\n[\u{17f}-\u{c0}]*.txt\n");
        let store = p.store().case_insensitive(ignores_case);
        let error = store.snapshot().unwrap_err();
        assert!(
            matches!(&error, CheckpointError::IgnoreRules { name, .. } if name == ".veronaignore"),
            "{error:?}"
        );
        let chain = ErrorChain::new(&error).to_string();
        assert!(
            chain.starts_with(
                "reading checkpoint ignore rules in .veronaignore: line 2 is not a valid pattern: "
            ),
            "{chain}"
        );
    }
}

/// A workspace that finds its ignore file under another case ignores case,
/// whatever the host does by default. Two names for one file look the same as
/// that, and two files do not.
#[cfg(unix)]
#[test]
fn patterns_ignore_case_where_the_workspace_does() {
    for same_file in [true, false] {
        let p = Project::new();
        let store = p.store().case_insensitive(false);
        let empty = store.snapshot().unwrap();
        p.write(".veronaignore", "Secrets/\n.VERONAIGNORE\n");
        let other = p.root.join(".VERONAIGNORE");
        if other.exists() {
            // A volume that ignores case, where there can be only one.
            return;
        }
        if same_file {
            fs::hard_link(p.root.join(".veronaignore"), other).unwrap();
        } else {
            fs::write(other, "").unwrap();
        }
        p.write("secrets/key", "x");
        p.write("plain", "x");
        let expected: &[&str] = if same_file {
            &["plain"]
        } else {
            &["plain", "secrets/key"]
        };
        assert_eq!(captured(&store, &empty), expected);
    }
}

/// Earlier versions captured a file whose case differs from its pattern, as a
/// store does that matches case. The rest of such a checkpoint is restored.
#[test]
fn an_earlier_checkpoint_restores_all_but_the_files_that_are_hidden_now() {
    let p = Project::new();
    p.write(".veronaignore", "Secrets/\n");
    for name in ["secrets/changed", "secrets/removed", "file"] {
        p.write(name, "before");
    }
    if p.root.join(".VERONAIGNORE").exists() {
        // Only an earlier version takes such a checkpoint on this volume. The
        // pattern here is then as the capture sees it.
        p.write(".veronaignore", "");
    }
    let saved = p.store().case_insensitive(false).snapshot().unwrap();
    p.write(".veronaignore", "Secrets/\n");
    p.write("secrets/changed", "after");
    fs::remove_file(p.root.join("secrets/removed")).unwrap();
    for name in ["secrets/added", "file", "added"] {
        p.write(name, "after");
    }
    let store = p.store().case_insensitive(true);
    store.restore(&saved).unwrap();
    assert_eq!(p.read("file"), b"before");
    assert!(!p.root.join("added").exists());
    // Nothing below the hidden directory is replaced, created or removed.
    assert_eq!(p.read("secrets/changed"), b"after");
    assert!(!p.root.join("secrets/removed").exists());
    assert_eq!(p.read("secrets/added"), b"after");

    // A file that is excluded as written still stops the restore, since the
    // rules changed after the capture.
    p.write(".veronaignore", "Secrets/\nfile\n");
    p.write("file", "after");
    let error = store.restore(&saved).unwrap_err();
    assert!(
        matches!(&error, CheckpointError::Obstructed { path } if path == Path::new("file")),
        "{error:?}"
    );
    assert_eq!(p.read("file"), b"after");
}

/// A `!` line brings nothing back from an excluded directory, as for Git and
/// the file tools. It does bring back a file that a pattern for files excludes.
#[test]
fn an_excluded_directory_excludes_everything_in_it() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    let store = p.store();
    let empty = store.snapshot().unwrap();
    p.write(
        ".veronaignore",
        "secrets/\ndrafts/*\n!*.md\n!/secrets/deep/\n!secrets/key\n",
    );
    p.write("secrets/tracked.md", "before");
    git(&p.root, &["add", "."]);
    for name in [
        "drafts/a.md",
        "drafts/a.txt",
        "drafts/deep/b.md",
        "notes.md",
        "secrets/a.md",
        "secrets/deep/b",
        "secrets/key",
        "sub/secrets/c.md",
    ] {
        p.write(name, "before");
    }
    // `drafts/*` excludes the directory `drafts/deep` too.
    assert_eq!(captured(&store, &empty), ["drafts/a.md", "notes.md"]);

    let saved = store.snapshot().unwrap();
    for name in ["notes.md", "secrets/a.md", "secrets/tracked.md"] {
        p.write(name, "after");
    }
    fs::remove_file(p.root.join("secrets/key")).unwrap();
    p.write("secrets/added.md", "after");
    p.write("added.md", "after");
    store.restore(&saved).unwrap();
    assert_eq!(p.read("notes.md"), b"before");
    assert!(!p.root.join("added.md").exists());
    for name in ["secrets/a.md", "secrets/tracked.md", "secrets/added.md"] {
        assert_eq!(p.read(name), b"after", "{name}");
    }
    assert!(!p.root.join("secrets/key").exists());
}

/// `*/` names every directory, and the root is not one of them.
#[test]
fn no_pattern_excludes_the_root() {
    for patterns in ["*/\n", "**/\n", "*/\n!plain/\n"] {
        let p = Project::new();
        let empty = p.store().snapshot().unwrap();
        p.write(".veronaignore", patterns);
        for name in ["file", "plain/file", "other/file"] {
            p.write(name, "x");
        }
        let mut expected = vec!["file"];
        if patterns.contains('!') {
            expected.push("plain/file");
        }
        assert_eq!(captured(&p.store(), &empty), expected, "{patterns:?}");
    }
}

/// Earlier versions let a `!` line bring a file back from an excluded
/// directory, so their checkpoints can hold one. Case counted in some of them.
#[test]
fn an_earlier_checkpoint_restores_all_but_the_files_in_a_directory_that_is_excluded() {
    for (patterns, ignores_case) in [
        ("secrets/\n!*.md\n", false),
        ("secrets/\n!*.md\n", true),
        ("Secrets/\n!*.md\n", true),
        // Only a version that ignored case took these.
        ("secrets/\n!*.MD\n", true),
        // Only a version for which case counted took these.
        ("secrets/\n!*.md\n*.MD\n", true),
    ] {
        let p = Project::new();
        p.write(".veronaignore", patterns);
        for name in ["secrets/changed.md", "secrets/removed.md", "file"] {
            p.write(name, "before");
        }
        // Without ignore files, this takes what an earlier version did.
        let earlier = p.store().with_ignore_files(Vec::new());
        let saved = earlier.snapshot().unwrap();
        p.write("secrets/changed.md", "after");
        fs::remove_file(p.root.join("secrets/removed.md")).unwrap();
        for name in ["secrets/added.md", "secrets/key", "file", "added"] {
            p.write(name, "after");
        }
        let store = p.store().case_insensitive(ignores_case);
        store.restore(&saved).unwrap();
        assert_eq!(p.read("file"), b"before", "{patterns:?}");
        assert!(!p.root.join("added").exists(), "{patterns:?}");
        // Nothing in the directory is replaced, created or removed.
        for name in ["secrets/changed.md", "secrets/added.md", "secrets/key"] {
            assert_eq!(p.read(name), b"after", "{patterns:?}: {name}");
        }
        assert!(!p.root.join("secrets/removed.md").exists(), "{patterns:?}");

        if patterns.starts_with("Secrets/") {
            // A version for which case counted took `secrets/key` too.
            continue;
        }
        // No version did with these patterns. So they changed after a capture
        // that holds it, and the restore stops.
        let saved = earlier.snapshot().unwrap();
        p.write("file", "after");
        p.write("secrets/key", "later");
        let error = store.restore(&saved).unwrap_err();
        let key = Path::new("secrets/key");
        assert!(
            matches!(&error, CheckpointError::Obstructed { path } if path == key),
            "{patterns:?}: {error:?}"
        );
        assert_eq!(p.read("file"), b"after", "{patterns:?}");
    }
}

/// The `ignore` crate and Git read some lines differently. A checkpoint leaves
/// out what either one excludes (#1475), as the file tools hide it.
#[test]
fn a_pattern_excludes_what_either_reading_of_it_does() {
    for ignores_case in [false, true] {
        let p = Project::new();
        let store = p.store().case_insensitive(ignores_case);
        let empty = store.snapshot().unwrap();
        p.write(
            ".veronaignore",
            "secret{1}.txt\n*.{pem,key}\n*.md\n!{a,b}.md\nsingle{\n",
        );
        for name in [
            "a.md",
            "secret1.txt",
            "secret{1}.txt",
            "server.key",
            "server.{pem,key}",
            "single",
            "single{",
            "sub/secret{1}.txt/file",
            "{a,b}.md",
        ] {
            p.write(name, "x");
        }
        assert_eq!(captured(&store, &empty), ["single"], "{ignores_case}");
    }
}

/// Earlier versions took a file that only Git's reading excludes. The rest of
/// such a checkpoint is restored.
#[test]
fn an_earlier_checkpoint_restores_all_but_the_files_that_only_git_excludes() {
    for ignores_case in [false, true] {
        let p = Project::new();
        p.write(".veronaignore", "secret{1}*\n*.md\n!{a,b}.md\n");
        let hidden = ["secret{1}", "a.md"];
        for name in hidden.into_iter().chain(["secret{1}-gone", "file"]) {
            p.write(name, "before");
        }
        // Without ignore files, this takes what an earlier version did.
        let earlier = p.store().with_ignore_files(Vec::new());
        let saved = earlier.snapshot().unwrap();
        for name in hidden.into_iter().chain(["file", "added", "secret{1}-new"]) {
            p.write(name, "after");
        }
        fs::remove_file(p.root.join("secret{1}-gone")).unwrap();
        let store = p.store().case_insensitive(ignores_case);
        store.restore(&saved).unwrap();
        assert_eq!(p.read("file"), b"before");
        assert!(!p.root.join("added").exists());
        for name in hidden.into_iter().chain(["secret{1}-new"]) {
            assert_eq!(p.read(name), b"after", "{name}");
        }
        assert!(!p.root.join("secret{1}-gone").exists());

        // Every version excludes this one, so the rules changed after the
        // capture, and the restore stops.
        p.write("secret1", "before");
        let saved = earlier.snapshot().unwrap();
        p.write("file", "after");
        let error = store.restore(&saved).unwrap_err();
        assert!(
            matches!(&error, CheckpointError::Obstructed { path } if path == Path::new("secret1")),
            "{error:?}"
        );
        assert_eq!(p.read("file"), b"after");
    }
}

/// `.worktreeinclude` keeps nothing away, so braces mean there what they always
/// have. A line that only Git can use counts all the same.
#[test]
fn braces_in_the_list_of_included_files_are_alternatives() {
    let p = Project::new();
    let store = p.store();
    let empty = store.snapshot().unwrap();
    p.write(".gitignore", "*.log\n");
    p.write(".worktreeinclude", "{a,b}.log\nc{.log\n\\{d,e\\}.log\n");
    for name in ["a.log", "{a,b}.log", "c{.log", "d.log", "{d,e}.log"] {
        p.write(name, "x");
    }
    assert_eq!(captured(&store, &empty), ["a.log", "c{.log", "{d,e}.log"]);
}

/// With `*/`, an earlier version left out the files at the root and recorded
/// that. Its checkpoint restores none of them, and a file added since is a
/// covered addition now.
#[test]
fn an_earlier_checkpoint_without_the_files_at_the_root_restores_none_of_them() {
    let p = Project::new();
    p.write(".veronaignore", "*/\n");
    // This leaves out and records every file, as `*/` did.
    p.write(".everything", "*\n");
    p.write("file", "before");
    p.write("sub/file", "before");
    let earlier = vec![IgnoreFileName::new(".everything").unwrap()];
    let saved = p.store().with_ignore_files(earlier).snapshot().unwrap();
    for name in ["file", "added", "sub/file", "sub/added"] {
        p.write(name, "after");
    }
    p.store().restore(&saved).unwrap();
    assert!(!p.root.join("added").exists());
    for name in ["file", "sub/file", "sub/added"] {
        assert_eq!(p.read(name), b"after", "{name}");
    }
}

/// In `.worktreeinclude`, a `!` line takes something back out of a directory.
/// There, too, no line matches the root.
#[test]
fn an_included_directory_leaves_out_what_a_later_line_takes_out() {
    let p = Project::new();
    let store = p.store();
    let empty = store.snapshot().unwrap();
    p.write(".gitignore", "build/\n*.log\n");
    p.write(
        ".worktreeinclude",
        "build/\n!build/cache/\n!*.key\nbuild/cache/keep\n",
    );
    for name in [
        "build/out",
        "build/a.key",
        "build/cache/x",
        "build/cache/keep",
    ] {
        p.write(name, "before");
    }
    p.write("root.log", "before");
    p.write("sub/deep.log", "before");
    assert_eq!(captured(&store, &empty), ["build/cache/keep", "build/out"]);

    // For `*/`, an earlier version took `root.log` as well. Its checkpoint
    // still restores that file.
    p.write(".worktreeinclude", "*.log\n");
    let saved = store.snapshot().unwrap();
    p.write(".worktreeinclude", "*/\n");
    assert_eq!(
        captured(&store, &empty),
        [
            "build/a.key",
            "build/cache/keep",
            "build/cache/x",
            "build/out",
            "sub/deep.log",
        ]
    );
    for name in ["root.log", "sub/deep.log", "added.log"] {
        p.write(name, "after");
    }
    store.restore(&saved).unwrap();
    assert_eq!(p.read("root.log"), b"before");
    assert_eq!(p.read("sub/deep.log"), b"before");
    // Nothing covers this one, so it is no covered addition.
    assert_eq!(p.read("added.log"), b"after");
}

/// The default on a real disk. CI runs this on macOS, where Git lists a
/// tracked file as its index spells it and the disk has another case.
#[test]
fn a_checkpoint_follows_the_case_rule_of_the_disk() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    let empty = p.store().snapshot().unwrap();
    p.write(".veronaignore", "Vault/\n*.key\n!KEEP.key\n\u{c9}tude\n");
    for name in ["VAULT/tracked", "Plain"] {
        p.write(name, "before");
    }
    git(&p.root, &["add", "."]);
    // By way of another name, since the two are one directory on some disks.
    fs::rename(p.root.join("VAULT"), p.root.join("moving")).unwrap();
    fs::rename(p.root.join("moving"), p.root.join("vault")).unwrap();
    for name in ["vault/new", "some.key", "keep.key", "e\u{301}tude"] {
        p.write(name, "before");
    }
    let disk_ignores_case = p.root.join("VAULT").exists();
    let ignores_case = disk_ignores_case || NormalizedPath::HOST_IGNORES_CASE;
    let store = p.store();
    let paths = captured(&store, &empty);
    if !ignores_case {
        // On a disk that tells case apart, `vault` is another directory.
        assert_eq!(
            paths,
            ["Plain", "e\u{301}tude", "vault/new", "vault/tracked"]
        );
        return;
    }
    assert_eq!(paths, ["Plain", "keep.key"]);

    let saved = store.snapshot().unwrap();
    for name in ["Plain", "keep.key", "vault/tracked", "vault/new"] {
        p.write(name, "after");
    }
    store.restore(&saved).unwrap();
    for (name, expected) in [
        ("Plain", "before"),
        ("keep.key", "before"),
        ("vault/tracked", "after"),
        ("vault/new", "after"),
    ] {
        assert_eq!(p.read(name), expected.as_bytes(), "{name}");
    }
}

/// The names in a directory as the disk spells them.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .expect("list fixture directory")
        .map(|child| child.expect("fixture entry").file_name())
        .map(|name| name.into_string().expect("fixture name"))
        .filter(|name| name != ".git")
        .collect();
    names.sort();
    names
}

/// Whether the fixture's disk finds a file under a name in another case.
fn disk_ignores_case(p: &Project) -> bool {
    p.write("case probe", "");
    let found = p.root.join("CASE PROBE").exists();
    fs::remove_file(p.root.join("case probe")).expect("remove probe");
    found
}

/// Renames by way of another name, since the two are one on some disks.
fn respell(p: &Project, from: &str, to: &str) {
    fs::rename(p.root.join(from), p.root.join("moving")).expect("rename fixture");
    fs::rename(p.root.join("moving"), p.root.join(to)).expect("rename fixture");
}

/// `git mv readme.md README.md` leaves one file on a disk that ignores case,
/// and CI runs this on one on macOS. The results are the same on every disk.
#[test]
fn a_rename_that_changes_only_the_case_is_undone() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    for name in ["readme.md", "same.md", "Docs/guide/a.md", "Docs/b.md"] {
        p.write(name, "before");
    }
    git(&p.root, &["add", "."]);
    let store = p.store();
    let saved = store.snapshot().unwrap();

    git(&p.root, &["mv", "readme.md", "README.md"]);
    git(&p.root, &["mv", "same.md", "Same.md"]);
    git(&p.root, &["mv", "Docs", "moving"]);
    git(&p.root, &["mv", "moving", "docs"]);
    git(&p.root, &["mv", "docs/guide/a.md", "docs/guide/A.md"]);
    p.write("README.md", "after");
    p.write("docs/guide/A.md", "after");
    p.write("docs/added.md", "after");
    let index = git(&p.root, &["ls-files", "-s"]);
    store.restore(&saved).unwrap();

    for name in ["readme.md", "same.md", "Docs/guide/a.md", "Docs/b.md"] {
        assert_eq!(p.read(name), b"before", "{name}");
    }
    let mut expected = vec!["Docs", "readme.md", "same.md"];
    if !disk_ignores_case(&p) {
        // Another directory there. A restore leaves an empty one.
        assert!(contents(&p.root.join("docs")).is_empty());
        expected.insert(1, "docs");
    }
    assert_eq!(names(&p.root), expected);
    assert_eq!(names(&p.root.join("Docs")), ["b.md", "guide"]);
    assert_eq!(names(&p.root.join("Docs/guide")), ["a.md"]);
    assert_eq!(git(&p.root, &["ls-files", "-s"]), index);
}

/// Without a Git index, the names come from the disk. A second restore has
/// nothing left to do.
#[test]
fn a_restored_plain_directory_has_the_captured_tree_after_a_case_rename() {
    let p = Project::new();
    for name in ["notes.txt", "Sub/one", "Sub/\u{e9}tude"] {
        p.write(name, "before");
    }
    let store = p.store();
    let saved = store.snapshot().unwrap();
    respell(&p, "notes.txt", "Notes.TXT");
    respell(&p, "Sub/\u{e9}tude", "Sub/\u{c9}tude");
    respell(&p, "Sub", "SUB");
    p.write("SUB/one", "after");
    for _ in 0..2 {
        store.restore(&saved).unwrap();
        assert_eq!(store.snapshot().unwrap().tree, saved.tree);
    }
}

/// A file can take the place of a directory whose name differs only in case,
/// and the other way around.
#[test]
fn a_file_and_a_directory_in_another_case_replace_each_other() {
    let p = Project::new();
    p.write("One", "before");
    p.write("Two/file", "before");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    fs::remove_file(p.root.join("One")).unwrap();
    fs::remove_dir_all(p.root.join("Two")).unwrap();
    p.write("one/file", "after");
    p.write("two", "after");
    store.restore(&saved).unwrap();
    assert_eq!(store.snapshot().unwrap().tree, saved.tree);
}

/// The captured path has two more names below the one that is no directory now.
#[test]
fn a_directory_comes_back_when_a_file_or_a_link_took_its_place() {
    let p = Project::new();
    p.write("dir/sub/file", "before");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    let outside = p.data.join("outside");
    fs::create_dir_all(outside.join("sub")).unwrap();
    fs::write(outside.join("sub/file"), "external").unwrap();
    let dir = p.root.join("dir");
    for link in [false, true] {
        fs::remove_dir_all(&dir).unwrap();
        if link {
            std::os::unix::fs::symlink(&outside, &dir).unwrap();
        } else {
            p.write("dir", "after");
        }
        store.restore(&saved).unwrap();
        assert_eq!(store.snapshot().unwrap(), saved);
        assert_eq!(p.read("dir/sub/file"), b"before");
    }
    assert_eq!(fs::read(outside.join("sub/file")).unwrap(), b"external");
}

/// Git can list one file under two names. The second is no covered addition.
#[test]
fn a_second_name_for_a_captured_file_in_the_index_does_not_remove_it() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("Makefile", "before");
    git(&p.root, &["add", "."]);
    let store = p.store();
    let saved = store.snapshot().unwrap();
    let blob = git(&p.root, &["hash-object", "Makefile"]);
    let entry = format!("100644,{blob},makefile");
    git(&p.root, &["update-index", "--add", "--cacheinfo", &entry]);
    assert_eq!(git(&p.root, &["ls-files"]), "Makefile\nmakefile");
    let both = store.snapshot().unwrap();

    store.restore(&saved).unwrap();
    assert_eq!(p.read("Makefile"), b"before");

    // The checkpoint can have the two names as well.
    git(&p.root, &["rm", "-q", "--cached", "Makefile"]);
    p.write("Makefile", "after");
    if disk_ignores_case(&p) {
        store.restore(&both).unwrap();
        assert_eq!(p.read("Makefile"), b"before");
        assert_eq!(names(&p.root), ["Makefile"]);
    }
}

/// A file that the capture left out is still left alone when its name has
/// another case now and Git tracks it.
#[test]
fn a_skipped_or_excluded_file_stays_after_a_case_rename() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write(".git/info/exclude", "Build/\n");
    p.write("large.bin", "more than eight bytes");
    p.write("Build/out", "mine");
    let store = p.store().with_untracked_limit(8);
    let saved = store.snapshot().unwrap();
    assert_eq!(saved.skipped.len(), 1);
    if !disk_ignores_case(&p) {
        // They would be additions there.
        return;
    }
    respell(&p, "large.bin", "Large.bin");
    respell(&p, "Build", "build");
    p.write("added", "after");
    git(&p.root, &["add", "-f", "."]);
    store.restore(&saved).unwrap();
    assert_eq!(names(&p.root), ["Large.bin", "build"]);
    assert_eq!(p.read("Large.bin"), b"more than eight bytes");
    assert_eq!(p.read("build/out"), b"mine");
}

/// Git keeps the name in its index when only the disk has another case, so a
/// checkpoint does not know the name on the disk. The restore leaves it.
#[test]
fn a_name_that_git_spells_as_the_checkpoint_does_stays_on_the_disk() {
    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("Plain", "before");
    p.write("Sub/file", "before");
    git(&p.root, &["add", "."]);
    if !disk_ignores_case(&p) {
        // Git sees a deletion and an addition there.
        return;
    }
    respell(&p, "Plain", "plain");
    respell(&p, "Sub", "sub");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    p.write("plain", "after");
    fs::remove_file(p.root.join("sub/file")).unwrap();
    p.write("sub/other", "after");
    git(&p.root, &["add", "sub/other"]);
    store.restore(&saved).unwrap();
    assert_eq!(p.read("plain"), b"before");
    assert_eq!(p.read("sub/file"), b"before");
    assert_eq!(names(&p.root), ["plain", "sub"]);
    assert_eq!(names(&p.root.join("sub")), ["file"]);
}

/// Where case counts, two names are two files, even when they are links to one
/// file, and each has its own place in the checkpoint.
#[test]
fn a_disk_that_keeps_case_apart_keeps_two_names_apart() {
    let p = Project::new();
    if disk_ignores_case(&p) {
        return;
    }
    p.write("readme", "before");
    p.write("README", "BEFORE");
    p.write("linked", "before");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    p.write("readme", "after");
    p.write("README", "AFTER");
    fs::hard_link(p.root.join("linked"), p.root.join("Linked")).unwrap();
    store.restore(&saved).unwrap();
    assert_eq!(names(&p.root), ["README", "linked", "readme"]);
    assert_eq!(p.read("README"), b"BEFORE");
    assert_eq!(p.read("readme"), b"before");
    assert_eq!(p.read("linked"), b"before");

    // An excluded file under the other name is not in the way.
    fs::remove_file(p.root.join("linked")).unwrap();
    p.write(".veronaignore", "/Linked\n");
    p.write("Linked", "mine");
    store.case_insensitive(false).restore(&saved).unwrap();
    assert_eq!(p.read("linked"), b"before");
    assert_eq!(p.read("Linked"), b"mine");
}

/// The restore looks for the name on the disk in the list of the directory. A
/// directory can refuse the list and still give access to its files.
#[cfg(unix)]
#[test]
fn a_restore_reaches_a_file_in_a_directory_that_it_cannot_list() {
    use std::os::unix::fs::PermissionsExt;

    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write("closed/file", "before");
    git(&p.root, &["add", "."]);
    let store = p.store();
    let saved = store.snapshot().unwrap();
    p.write("closed/file", "after");
    let closed = p.root.join("closed");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o311)).unwrap();
    let result = store.restore(&saved);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
    assert_eq!(p.read("closed/file"), b"before");
}

/// An excluded file can be in a directory that has closed since the capture.
/// The restore has nothing to do there. A process with every right gets in.
#[cfg(unix)]
#[test]
fn a_closed_directory_with_excluded_files_does_not_stop_a_restore() {
    use std::os::unix::fs::PermissionsExt;

    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    p.write(".git/info/exclude", "private/\n");
    p.write("private/deep/file", "mine");
    p.write("covered", "before");
    let store = p.store();
    let saved = store.snapshot().unwrap();
    let private = p.root.join("private");
    // Neither the list nor the files, and then the list alone.
    for mode in [0o000, 0o600] {
        p.write("covered", "after");
        p.write("added", "after");
        fs::set_permissions(&private, fs::Permissions::from_mode(mode)).unwrap();
        let result = store.restore(&saved);
        fs::set_permissions(&private, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(p.read("covered"), b"before");
        assert_eq!(names(&p.root), ["covered", "private"]);
        assert_eq!(p.read("private/deep/file"), b"mine");
    }
}

/// The renamed file is never gone, not even when the restore fails before it
/// gets to it. A process with every right gets past the failure.
#[cfg(unix)]
#[test]
fn a_restore_that_fails_does_not_lose_a_file_renamed_in_case() {
    use std::os::unix::fs::PermissionsExt;

    let p = Project::new();
    git(&p.root, &["init", "-b", "main"]);
    // Restored before `README.md`, by the order of the names.
    p.write("Locked/file", "before");
    p.write("readme.md", "before");
    git(&p.root, &["add", "."]);
    let store = p.store();
    let saved = store.snapshot().unwrap();
    if !disk_ignores_case(&p) {
        return;
    }
    git(&p.root, &["mv", "readme.md", "README.md"]);
    p.write("README.md", "after");
    p.write("Locked/file", "after");
    let locked = p.root.join("Locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let result = store.restore(&saved);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if let Err(error) = result {
        assert!(matches!(error, CheckpointError::Io(_)), "{error:?}");
        assert_eq!(p.read("Locked/file"), b"after");
        assert_eq!(p.read("README.md"), b"after");
        store.restore(&saved).unwrap();
    }
    assert_eq!(p.read("readme.md"), b"before");
    assert_eq!(names(&p.root), ["Locked", "readme.md"]);
}
