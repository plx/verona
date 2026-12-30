//! Compare Git summaries with real fixture repositories (#191, #1071).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests build fixture repositories with the git command"
)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use verona_checkpoint::git::{DiffSummary, InspectError, inspect};
use verona_types::error::ErrorChain;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("absent-config"))
        .args(args)
        .output()
        .expect("run fixture Git")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = run(dir, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("Git fixture output is UTF-8")
        .trim()
        .to_owned()
}

#[test]
fn unborn_then_staged_unstaged_and_ignored_changes_preserve_the_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert_eq!(inspect(root).unwrap(), None);
    git(root, &["init", "-b", "main"]);
    let unborn = inspect(root).unwrap().expect("a checkout");
    assert_eq!(unborn.branch.as_deref(), Some("main"));
    assert_eq!(unborn.commit, None);
    assert!(unborn.is_clean());
    fs::write(root.join("a"), "original\n").unwrap();
    fs::write(root.join("b"), "original\n").unwrap();
    fs::write(root.join(".gitignore"), "ignored\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "fixture"]);
    let commit = git(root, &["rev-parse", "HEAD"]);
    fs::write(root.join("a"), "staged value\n").unwrap();
    git(root, &["add", "a"]);
    fs::write(root.join("a"), "new unstaged value\n").unwrap();
    fs::remove_file(root.join("b")).unwrap();
    fs::write(root.join("added"), "new").unwrap();
    git(root, &["add", "added"]);
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/untracked"), "?").unwrap();
    fs::write(root.join("sub/another"), "?").unwrap();
    fs::write(root.join("ignored"), "ignored").unwrap();
    let before = fs::read(root.join(".git/index")).unwrap();
    let state = inspect(&root.join("sub")).unwrap().expect("a checkout");
    assert_eq!(state.commit, Some(commit.parse().unwrap()));
    // `verona inspect git --json` prints this.
    let json = serde_json::to_value(&state).unwrap();
    assert_eq!(json["commit"], *commit);
    assert_eq!(
        state.staged,
        DiffSummary {
            added: 1,
            modified: 1,
            deleted: 0
        }
    );
    assert_eq!(
        state.unstaged,
        DiffSummary {
            added: 0,
            modified: 1,
            deleted: 1
        }
    );
    assert_eq!(state.untracked, 2);
    assert_eq!(state.conflicts, 0);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
    let linked = temp.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().unwrap(),
            "HEAD",
        ],
    );
    let other = inspect(&linked).unwrap().expect("a linked worktree");
    assert_eq!(other.branch, None);
    assert_eq!(other.commit, Some(commit.parse().unwrap()));
    assert!(other.is_clean());
}

#[test]
fn only_a_missing_repository_is_none() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside/sub");
    fs::create_dir_all(&outside).unwrap();
    assert_eq!(inspect(&outside).unwrap(), None);
    // A start that cannot be read is not evidence that no repository exists.
    let missing = inspect(&temp.path().join("missing")).expect_err("unreadable starting point");
    assert!(matches!(missing, InspectError::Discovery(_)), "{missing:?}");

    let bare = temp.path().join("bare.git");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    let error = inspect(&bare).expect_err("a bare repository has no working tree");
    assert!(matches!(error, InspectError::NoWorktree), "{error:?}");
    assert!(error.to_string().contains("no working tree"), "{error}");
}

#[test]
fn damaged_metadata_is_an_error_not_a_missing_repository() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("tracked"), "base\n").unwrap();
    git(root, &["add", "tracked"]);
    git(root, &["commit", "-m", "base"]);
    assert!(inspect(root).unwrap().expect("a checkout").is_clean());

    // Discovery does not read the index, so this damage is reported by the
    // status walk after the repository has been found.
    let index = root.join(".git/index");
    let intact = fs::read(&index).unwrap();
    fs::write(&index, b"DIRC not an index").unwrap();
    let error = inspect(root).expect_err("a corrupt index");
    assert!(matches!(error, InspectError::Status(_)), "{error:?}");
    let chain = ErrorChain::new(&error).to_string();
    assert!(chain.starts_with("reading Git status: "), "{chain}");
    fs::write(&index, intact).unwrap();

    let config = root.join(".git/config");
    let original = fs::read(&config).unwrap();
    fs::write(&config, "[core\n").unwrap();
    assert!(inspect(root).is_err(), "a malformed repository config");
    fs::write(&config, original).unwrap();
    assert!(inspect(root).unwrap().is_some());
}

#[test]
fn conflicted_path_is_counted_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("tracked"), "base\n").unwrap();
    git(root, &["add", "tracked"]);
    git(root, &["commit", "-m", "base"]);
    git(root, &["switch", "-c", "topic"]);
    fs::write(root.join("tracked"), "topic\n").unwrap();
    git(root, &["commit", "-am", "topic"]);
    git(root, &["switch", "main"]);
    fs::write(root.join("tracked"), "main\n").unwrap();
    git(root, &["commit", "-am", "main"]);
    assert!(!run(root, &["merge", "topic"]).status.success());
    let state = inspect(root).unwrap().expect("a checkout");
    assert_eq!(state.conflicts, 1);
    assert_eq!(state.staged.total(), 0);
    assert_eq!(state.unstaged.total(), 0);
    assert!(!state.is_clean());
}

#[test]
fn explicit_exclusions_and_hidden_untracked_directory_counts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("checkout");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-b", "main"]);
    let excludes = temp.path().join("global excludes");
    fs::write(&excludes, "ignored.txt\n").unwrap();
    git(
        &root,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    git(&root, &["config", "status.showUntrackedFiles", "no"]);
    fs::write(root.join("ignored.txt"), "ignored").unwrap();
    assert!(inspect(&root).unwrap().expect("a checkout").is_clean());
    fs::write(root.join("keep.txt"), "untracked").unwrap();
    assert_eq!(inspect(&root).unwrap().expect("a checkout").untracked, 1);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(24))]
    #[test]
    fn counts_match_git_porcelain_for_mixed_staged_and_worktree_edits(actions in proptest::collection::vec(0_u8..6, 1..9)) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-b", "main"]);
        let files: Vec<_> = actions.iter().enumerate().map(|(i,_)|format!("test {i}\nfile")).collect();
        for file in &files { fs::write(root.join(file),"base\n").unwrap(); }
        git(root,&["add","."]);git(root,&["commit","-m","base"]);
        for (file,action) in files.iter().zip(&actions) {
            match action {
                0 => {},
                1 => fs::write(root.join(file),"unstaged bytes").unwrap(),
                2 | 3 => {fs::write(root.join(file),"staged bytes").unwrap();git(root,&["add","--",file]);if *action==3 {fs::write(root.join(file),"later bytes").unwrap();}},
                4 => fs::remove_file(root.join(file)).unwrap(),
                _ => {git(root,&["rm","--",file]);fs::write(root.join(file),"untracked replacement").unwrap();},
            }
        }
        let status=run(root,&["--no-optional-locks", "status","--porcelain=v1","--no-renames","-z","-uall"]);
        assert!(status.status.success());
        let lines:Vec<_>=status.stdout.split(|&c| c==0).filter(|r| !r.is_empty()).collect();
        let summary = inspect(root).unwrap().expect("a checkout");
        let count = |i:usize, byte:u8| lines.iter().filter(|line| line[i]==byte).count();
        proptest::prop_assert_eq!(summary.staged.modified,count(0,b'M'));
        proptest::prop_assert_eq!(summary.staged.deleted,count(0,b'D'));
        proptest::prop_assert_eq!(summary.unstaged.modified,count(1,b'M'));
        proptest::prop_assert_eq!(summary.unstaged.deleted,count(1,b'D'));
        proptest::prop_assert_eq!(summary.untracked,count(0,b'?'));
    }
}
