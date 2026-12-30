//! Upstream apply-patch filesystem cases and Verona authorization/tracking regressions (#175).

#![cfg(test)]

use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use tempfile::tempdir;
use verona_exec::{env::Environment, local::LocalEnvironment};
use verona_tools_fs::state::{FileSnapshot, FileStateTracker, ReadRange};
use verona_tools_patch::{Change, Patch};
use verona_types::LineNumber;

#[derive(Deserialize)]
struct Scenario {
    name: String,
    input: BTreeMap<String, String>,
    patch: String,
    expected: BTreeMap<String, String>,
}

async fn seed(
    env: &LocalEnvironment,
    tracker: &FileStateTracker,
    path: &str,
    content: &[u8],
    seen: ReadRange,
) {
    env.write_atomic(Path::new(path), content)
        .await
        .expect("create input file");
    let path = env.resolve(Path::new(path)).expect("resolve input");
    let snapshot = FileSnapshot::new(
        content,
        env.metadata(&path).await.expect("input metadata").modified,
    );
    tracker.record_read(&path, snapshot, seen);
}

fn tree(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
    for entry in fs::read_dir(dir).expect("scenario directory") {
        let path = entry.expect("scenario entry").path();
        let relative = path
            .strip_prefix(root)
            .expect("path under scenario root")
            .to_str()
            .expect("UTF-8 fixture name")
            .replace('\\', "/");
        if path.is_dir() {
            out.insert(relative, None);
            tree(root, &path, out);
        } else {
            out.insert(relative, Some(fs::read(&path).expect("read scenario file")));
        }
    }
}

#[tokio::test]
async fn matches_upstream_trees_and_line_endings() {
    let mut cases: Vec<Scenario> =
        serde_json::from_str(include_str!("fixtures/codex-scenarios.json")).unwrap();
    assert_eq!(cases.len(), 25);
    cases.extend(
        serde_json::from_str::<Vec<Scenario>>(include_str!("fixtures/codex-line-cases.json"))
            .unwrap(),
    );
    for case in cases {
        let dir = tempdir().unwrap();
        let env = LocalEnvironment::new(dir.path()).unwrap();
        let tracker = FileStateTracker::new();
        for (path, text) in case.input {
            seed(&env, &tracker, &path, text.as_bytes(), ReadRange::Full).await;
        }
        let outcome = match Patch::parse(&case.patch) {
            Ok(patch) => patch.apply(&env, &tracker, |_, _| true).await,
            Err(e) => Err(e),
        };
        let number = case
            .name
            .split('_')
            .next()
            .and_then(|n| n.parse::<u32>().ok());
        assert_eq!(
            outcome.is_err(),
            matches!(number, Some(5..=9 | 12 | 13 | 15)),
            "{}: {outcome:?}",
            case.name
        );
        let mut actual = BTreeMap::new();
        tree(dir.path(), dir.path(), &mut actual);
        let mut expected = BTreeMap::new();
        for (path, text) in case.expected {
            for parent in Path::new(&path)
                .ancestors()
                .skip(1)
                .take_while(|p| !p.as_os_str().is_empty())
            {
                expected.insert(parent.to_str().unwrap().replace('\\', "/"), None);
            }
            expected.insert(path, Some(text.into_bytes()));
        }
        assert_eq!(actual, expected, "{}", case.name);
        if number == Some(15) {
            let already_written = env.resolve(Path::new("created.txt")).unwrap();
            assert_eq!(
                outcome.unwrap_err().completed,
                [Change::Written(already_written.to_path_buf())]
            );
            assert!(tracker.get(&already_written).is_some());
        }
    }
}

fn patch_text(body: &str) -> String {
    format!("*** Begin Patch\n{body}\n*** End Patch")
}

fn patch(body: &str) -> Patch {
    Patch::parse(&patch_text(body)).expect("well-formed test patch")
}

#[tokio::test]
async fn stale_source_or_destination_refuses_the_entire_patch() {
    for stale in ["origin", "target"] {
        let dir = tempdir().unwrap();
        let env = LocalEnvironment::new(dir.path()).unwrap();
        let tracker = FileStateTracker::new();
        for path in ["origin", "target"] {
            seed(&env, &tracker, path, b"known\n", ReadRange::Full).await;
        }
        fs::write(dir.path().join(stale), "newer\n").unwrap();
        let change = patch(
            "*** Add File: first\n+hello\n*** Update File: origin\n*** Move to: target\n@@\n-known\n+replacement",
        );
        let error = change.apply(&env, &tracker, |_, _| true).await.unwrap_err();
        assert!(error.message.contains("changed"), "{error}");
        assert_eq!(error.completed, []);
        assert!(!dir.path().join("first").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join(stale)).unwrap(),
            "newer\n"
        );
    }
}

#[tokio::test]
async fn update_after_partial_read_keeps_the_range_and_full_replacement_check() {
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    let range = ReadRange::Lines {
        first: LineNumber::FIRST,
        count: 1,
    };
    seed(&env, &tracker, "one", b"one\ntwo\n", range).await;
    patch("*** Update File: one\n@@\n-one\n+changed")
        .apply(&env, &tracker, |_, _| true)
        .await
        .unwrap();
    let path = env.resolve(Path::new("one")).unwrap();
    assert_eq!(tracker.get(&path).unwrap().range, range);
    assert!(
        patch("*** Add File: one\n+overwrite")
            .apply(&env, &tracker, |_, _| true)
            .await
            .is_err()
    );
    assert_eq!(fs::read(path).unwrap(), b"changed\ntwo\n");
}

#[tokio::test]
async fn policy_checks_move_destinations_and_workspace_confinement_before_writing() {
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    seed(&env, &tracker, "src", b"old\n", ReadRange::Full).await;
    for dest in ["private", "../outside"] {
        let change = patch(&format!(
            "*** Add File: first\n+created\n*** Update File: src\n*** Move to: {dest}\n@@\n-old\n+new"
        ));
        assert_eq!(
            change.paths().collect::<Vec<_>>(),
            [Path::new("first"), Path::new("src"), Path::new(dest)]
        );
        let err = change
            .apply(&env, &tracker, |_, p| !p.as_path().ends_with("private"))
            .await
            .unwrap_err();
        assert_eq!(err.completed, []);
        assert!(!dir.path().join("first").exists());
    }
}

#[tokio::test]
async fn overlapping_eof_chunks_leave_the_source_intact() {
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    seed(&env, &tracker, "one", b"one\n", ReadRange::Full).await;
    let change =
        patch("*** Update File: one\n@@\n-one\n+first\n@@\n-one\n+second\n*** End of File");
    assert!(change.apply(&env, &tracker, |_, _| true).await.is_err());
    assert_eq!(fs::read(dir.path().join("one")).unwrap(), b"one\n");
}

proptest::proptest! {
    #[test]
    fn a_generated_update_preserves_other_lines_and_their_terminators(
        before in proptest::collection::vec("[a-zA-Z0-9]{0,15}", 0..20),
        after in proptest::collection::vec("[a-zA-Z0-9]{0,15}", 0..20),
        inserted in "[a-zA-Z0-9]{0,25}",
        ending in proptest::prop_oneof![proptest::strategy::Just("\n"), proptest::strategy::Just("\r\n"), proptest::strategy::Just("\r")],
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let dir = tempdir().unwrap();
            let env = LocalEnvironment::new(dir.path()).unwrap();
            let tracker = FileStateTracker::new();
            let make = |middle: &str| before.iter().map(String::as_str).chain([middle]).chain(after.iter().map(String::as_str)).collect::<Vec<_>>().join(ending) + ending;
            seed(&env,&tracker,"file",make("!marker!").as_bytes(), ReadRange::Full).await;
            patch(&format!("*** Update File: file\n@@\n-!marker!\n+{inserted}")).apply(&env,&tracker,|_,_|true).await.unwrap();
            proptest::prop_assert_eq!(fs::read_to_string(dir.path().join("file")).unwrap(), make(&inserted));
            Ok(())
        })?;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_symlinks_obey_the_target_policy_and_deletion_unlinks_only_the_entry() {
    use std::os::unix::fs::symlink;
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    let target = env.resolve(Path::new("data/target")).unwrap();
    let alias = env.resolve(Path::new("alias")).unwrap();
    seed(&env, &tracker, "data/target", b"old\n", ReadRange::Full).await;
    symlink(&target, &alias).unwrap();
    tracker.record_read(&alias, FileSnapshot::new(b"old\n", None), ReadRange::Full);
    let update = patch("*** Update File: alias\n@@\n-old\n+new");
    assert!(
        update
            .apply(&env, &tracker, |_, t| t.as_path() != target.as_path())
            .await
            .is_err()
    );
    assert_eq!(fs::read(&target).unwrap(), b"old\n");
    update.apply(&env, &tracker, |_, _| true).await.unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"new\n");
    patch("*** Delete File: alias")
        .apply(&env, &tracker, |_, _| true)
        .await
        .unwrap();
    assert!(fs::symlink_metadata(&alias).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"new\n");
    assert!(tracker.get(&alias).is_none());

    let outside = tempdir().unwrap();
    let other = outside.path().join("other");
    fs::write(&other, "outside").unwrap();
    symlink(outside.path(), dir.path().join("remote")).unwrap();
    let denied = patch("*** Add File: first\n+first\n*** Delete File: remote/other")
        .apply(&env, &tracker, |_, _| true)
        .await
        .unwrap_err();
    assert_eq!(denied.completed, []);
    assert_eq!(fs::read(&other).unwrap(), b"outside");
    assert!(!dir.path().join("first").exists());
}

#[tokio::test]
async fn named_environment_and_ordered_changes_are_preserved() {
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    let change = patch("*** Environment ID: elsewhere\n*** Add File: txt\n+hello");
    assert!(change.apply(&env, &tracker, |_, _| true).await.is_err());
    let change = patch(&format!(
        "*** Environment ID: {}\n*** Add File: a\n+first\n*** Update File: a\n*** Move to: b\n@@\n-first\n+second",
        env.id().as_str()
    ));
    let a = env.resolve(Path::new("a")).unwrap();
    let b = env.resolve(Path::new("b")).unwrap();
    assert_eq!(
        change.apply(&env, &tracker, |_, _| true).await.unwrap(),
        [
            Change::Written(a.to_path_buf()),
            Change::Written(b.to_path_buf()),
            Change::Removed(a.to_path_buf())
        ]
    );
    assert!(tracker.get(&a).is_none());
    assert!(
        tracker
            .check_write(&b, "b", Some(&FileSnapshot::new(b"second\n", None)))
            .is_ok()
    );
}

#[tokio::test]
async fn move_rechecks_source_after_destination_inspection() {
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    for file in ["src", "dst"] {
        seed(&env, &tracker, file, b"original\n", ReadRange::Full).await;
    }
    let inspections = AtomicUsize::new(0);
    let change = patch("*** Update File: src\n*** Move to: dst\n@@\n-original\n+moved");
    let err = change
        .apply(&env, &tracker, |given, _| {
            if given == Path::new("dst") && inspections.fetch_add(1, Ordering::Relaxed) == 1 {
                fs::write(dir.path().join("src"), "concurrent").unwrap();
            }
            true
        })
        .await
        .unwrap_err();
    assert_eq!(err.completed, []);
    assert_eq!(fs::read(dir.path().join("dst")).unwrap(), b"original\n");
    assert_eq!(fs::read(dir.path().join("src")).unwrap(), b"concurrent");
}

#[tokio::test]
async fn an_unlinked_file_can_be_replaced_with_an_authorized_directory_tree() {
    for first in [
        "*** Delete File: a",
        "*** Update File: a\n*** Move to: b\n@@\n-old\n+moved",
    ] {
        for allowed in [true, false] {
            let dir = tempdir().unwrap();
            let env = LocalEnvironment::new(dir.path()).unwrap();
            let tracker = FileStateTracker::new();
            seed(&env, &tracker, "a", b"old\n", ReadRange::Full).await;
            let leaf = env.resolve(Path::new("a/nested/child")).unwrap();
            let outcome = patch(&format!("{first}\n*** Add File: a/nested/child\n+child"))
                .apply(&env, &tracker, |_, physical| {
                    allowed || physical.as_path() != leaf.as_path()
                })
                .await;
            if allowed {
                outcome.unwrap();
                assert_eq!(fs::read(leaf).unwrap(), b"child\n");
            } else {
                assert_eq!(outcome.unwrap_err().completed, []);
                assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"old\n");
                assert!(!dir.path().join("b").exists());
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn replacing_a_symlink_resolves_the_new_directory_from_its_physical_parent() {
    use std::os::unix::fs::symlink;
    let dir = tempdir().unwrap();
    let env = LocalEnvironment::new(dir.path()).unwrap();
    let tracker = FileStateTracker::new();
    seed(&env, &tracker, "old-target", b"known", ReadRange::Full).await;
    let alias = env.resolve(Path::new("alias")).unwrap();
    symlink("old-target", &alias).unwrap();
    tracker.record_read(&alias, FileSnapshot::new(b"known", None), ReadRange::Full);
    let change = patch("*** Delete File: alias\n*** Add File: alias/new\n+new");
    let projected = alias.join("new");
    let denied = change
        .apply(&env, &tracker, |_, actual| actual.as_path() != projected)
        .await
        .unwrap_err();
    assert_eq!(denied.completed, []);
    assert!(alias.is_symlink());
    change.apply(&env, &tracker, |_, _| true).await.unwrap();
    assert_eq!(fs::read(projected).unwrap(), b"new\n");
    assert_eq!(fs::read(dir.path().join("old-target")).unwrap(), b"known");
}

/// A Git checkout whose `.gitignore` excludes `*.log` and whose agent ignore
/// file excludes `secrets/`, with a file read in each.
async fn ignore_fixture() -> (tempfile::TempDir, LocalEnvironment, FileStateTracker) {
    let dir = tempdir().expect("fixture directory");
    fs::create_dir(dir.path().join(".git")).expect("fixture checkout");
    let env = LocalEnvironment::new(dir.path()).expect("fixture environment");
    let tracker = FileStateTracker::new();
    seed(&env, &tracker, ".gitignore", b"*.log\n", ReadRange::Full).await;
    seed(
        &env,
        &tracker,
        ".veronaignore",
        b"secrets/\n",
        ReadRange::Full,
    )
    .await;
    seed(
        &env,
        &tracker,
        "secrets/key.txt",
        b"hunter2\n",
        ReadRange::Full,
    )
    .await;
    seed(&env, &tracker, "debug.log", b"started\n", ReadRange::Full).await;
    (dir, env, tracker)
}

#[tokio::test]
async fn agent_ignored_paths_are_refused_before_any_change() {
    let (dir, env, tracker) = ignore_fixture().await;
    let mut cases = vec![
        "*** Add File: secrets/new.txt\n+leaked",
        "*** Update File: secrets/key.txt\n@@\n-hunter2\n+leaked",
        "*** Update File: src/../secrets/key.txt\n@@\n-hunter2\n+leaked",
        "*** Delete File: secrets/key.txt",
        "*** Update File: debug.log\n*** Move to: secrets/moved.log\n@@\n-started\n+moved",
    ];
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alias = env.resolve(Path::new("alias")).unwrap();
        symlink("secrets/key.txt", &alias).unwrap();
        tracker.record_read(
            &alias,
            FileSnapshot::new(b"hunter2\n", None),
            ReadRange::Full,
        );
        symlink("secrets", dir.path().join("door")).unwrap();
        cases.extend([
            "*** Update File: alias\n@@\n-hunter2\n+leaked",
            "*** Add File: door/new.txt\n+leaked",
        ]);
    }
    let ignore = dir.path().join(".veronaignore");
    let unreadable = dir.path().join("secrets/.veronaignore");
    for broken in [true, false] {
        if broken {
            // An ignore file that cannot be read might hide the same paths.
            fs::remove_file(&ignore).unwrap();
            fs::create_dir(&unreadable).unwrap();
        } else {
            fs::remove_dir(&unreadable).unwrap();
            fs::write(&ignore, "secrets/\n").unwrap();
        }
        for body in &cases {
            // An earlier hunk on an allowed path does not run either.
            let failure = patch(&format!("*** Add File: first\n+first\n{body}"))
                .apply(&env, &tracker, |_, _| true)
                .await
                .unwrap_err();
            assert_eq!(failure.completed, [], "{body}");
            assert!(
                failure.message.starts_with("Permission denied: `")
                    && failure
                        .message
                        .contains("so the agent may not create, change or delete it"),
                "{body}: {}",
                failure.message
            );
            assert!(!dir.path().join("first").exists(), "{body}");
        }
    }
    assert_eq!(
        fs::read(dir.path().join("secrets/key.txt")).unwrap(),
        b"hunter2\n"
    );
    assert_eq!(
        fs::read(dir.path().join("debug.log")).unwrap(),
        b"started\n"
    );
    assert!(!dir.path().join("secrets/new.txt").exists());

    // A `.gitignore` rule does not stop a patch.
    patch("*** Update File: debug.log\n@@\n-started\n+patched")
        .apply(&env, &tracker, |_, _| true)
        .await
        .unwrap();
    assert_eq!(
        fs::read(dir.path().join("debug.log")).unwrap(),
        b"patched\n"
    );

    // Another filter can hide other files or none.
    let off = verona_tools_fs::visibility::PathVisibility::everything();
    patch("*** Update File: secrets/key.txt\n@@\n-hunter2\n+rotated")
        .apply_with_visibility(&env, &tracker, &off, |_, _| true)
        .await
        .unwrap();
    assert_eq!(
        fs::read(dir.path().join("secrets/key.txt")).unwrap(),
        b"rotated\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_chain_through_an_agent_ignored_directory_is_refused() {
    use std::os::unix::fs::symlink;

    let (dir, env, tracker) = ignore_fixture().await;
    // Records a read of `name`, a link, as the read tool would.
    let read = async |name: &str| {
        let path = env.resolve(Path::new(name)).unwrap();
        let bytes = env.read(&path).await.unwrap();
        let modified = env.metadata(&path).await.unwrap().modified;
        tracker.record_read(&path, FileSnapshot::new(&bytes, modified), ReadRange::Full);
    };
    // An allowed link to a link inside the excluded directory, which leads
    // back out to an allowed file.
    symlink("../debug.log", dir.path().join("secrets/out")).unwrap();
    symlink("secrets/out", dir.path().join("chain")).unwrap();
    read("chain").await;
    let failure = patch("*** Update File: chain\n@@\n-started\n+leaked")
        .apply(&env, &tracker, |_, _| true)
        .await
        .unwrap_err();
    assert_eq!(failure.completed, []);
    assert!(
        failure.message.starts_with(
            "Permission denied: `chain` follows symbolic links through a path a .veronaignore \
             file excludes, so the agent may not create, change or delete it."
        ),
        "{}",
        failure.message
    );
    assert_eq!(
        fs::read(dir.path().join("debug.log")).unwrap(),
        b"started\n"
    );

    // A chain of links through allowed paths only is patched.
    symlink("debug.log", dir.path().join("log-link")).unwrap();
    symlink("log-link", dir.path().join("log-chain")).unwrap();
    read("log-chain").await;
    patch("*** Update File: log-chain\n@@\n-started\n+patched")
        .apply(&env, &tracker, |_, _| true)
        .await
        .unwrap();
    assert_eq!(
        fs::read(dir.path().join("debug.log")).unwrap(),
        b"patched\n"
    );
}

#[tokio::test]
async fn the_tool_refuses_agent_ignored_paths_the_host_authorized() {
    use std::sync::Arc;
    use verona_tools::{
        context::{EnvironmentHandle, ToolContext, test_operation_id},
        tool::Tool,
    };
    use verona_tools_patch::tool::{PatchAccess, PatchTool};

    let (dir, env, tracker) = ignore_fixture().await;
    let env: Arc<dyn Environment> = Arc::new(env);
    let given = Path::new("secrets/key.txt");
    let physical = env
        .physical_path(&env.resolve(given).unwrap())
        .await
        .unwrap()
        .into_path_buf();
    let access = PatchAccess::new(Arc::clone(&env), [(given.to_owned(), physical)].into());
    let ctx =
        ToolContext::new(test_operation_id(1)).with_environment(EnvironmentHandle::new(access));
    let tool = PatchTool::new(Arc::new(tracker));
    assert!(tool.description().ends_with(
        "Paths that a .veronaignore file excludes cannot be added, changed, moved or deleted, \
         whatever the permission rules or approvals say. Do not reach them another way, such as \
         with a shell command; ask the user to change .veronaignore if you need one."
    ));
    let result = tool
        .call(
            &ctx,
            serde_json::json!({"patch": patch_text("*** Update File: secrets/key.txt\n@@\n-hunter2\n+leaked")}),
        )
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(
        result.joined_text().starts_with(
            "Permission denied: `secrets/key.txt` is excluded by a .veronaignore file"
        ),
        "{}",
        result.joined_text()
    );
    assert_eq!(
        fs::read(dir.path().join("secrets/key.txt")).unwrap(),
        b"hunter2\n"
    );
}
