//! Tokio children in a process tree of their own (#751).
#![cfg(unix)]
#![cfg(test)]

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncBufReadExt;
use tokio::task::JoinSet;
use verona_process::{ChildWrapper, CommandWrap, Leader, main_process, terminate, wrap};

/// Spawn `sh -c script` in a tree led as `leader`, with `MARKER` set to
/// `marker`, once the script has printed `started`.
async fn spawn(leader: Leader, script: &str, marker: &Path) -> Box<dyn ChildWrapper> {
    let mut command = CommandWrap::with_new("/bin/sh", |command| {
        command
            .args(["-c", script])
            .env("MARKER", marker)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
    });
    wrap(&mut command, leader);
    let mut child = command.spawn().expect("spawn");
    let stdout = child.stdout().take().expect("stdout");
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("the script should start")
        .expect("read stdout");
    assert_eq!(line.as_deref(), Some("started"));
    child
}

async fn assert_never_created(marker: &Path, after: Duration) {
    tokio::time::sleep(after).await;
    assert!(
        !marker.exists(),
        "a process outlived its tree and wrote {}",
        marker.display()
    );
}

const BACKGROUND_JOB: &str = r#"(sleep 1; touch "$MARKER") & echo started; sleep 30"#;

#[tokio::test]
async fn dropping_a_child_kills_its_tree_whichever_leader() {
    for leader in [Leader::Session, Leader::Group] {
        let dir = tempfile::tempdir().expect("scratch dir");
        let marker = dir.path().join("survived");
        drop(spawn(leader, BACKGROUND_JOB, &marker).await);
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }
}

#[tokio::test]
async fn the_main_process_is_the_program_that_was_started() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let mut child = spawn(Leader::Group, BACKGROUND_JOB, &dir.path().join("m")).await;
    let id = child.id();
    let main = main_process(child.as_mut());
    assert_eq!(main.id(), id);
    // The innermost layer is the one that returns itself.
    let address = std::ptr::from_mut(main).cast::<()>();
    assert!(std::ptr::eq(
        address,
        std::ptr::from_mut(main.inner_mut()).cast::<()>()
    ));
}

#[tokio::test]
async fn terminate_gives_the_tree_a_grace_period() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let marker = dir.path().join("cleaned");
    let mut child = spawn(
        Leader::Group,
        r#"trap 'touch "$MARKER"; exit 0' TERM; echo started; while :; do sleep 0.05; done"#,
        &marker,
    )
    .await;
    // The group may already be empty when the final kill runs.
    let _ = terminate(child.as_mut(), Duration::from_secs(5)).await;
    let status = child.wait().await.expect("wait");
    assert_eq!(status.code(), Some(0));
    assert!(marker.exists(), "the trap should have run");
}

#[tokio::test]
async fn terminate_without_grace_kills_at_once() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let marker = dir.path().join("survived");
    let mut child = spawn(Leader::Session, BACKGROUND_JOB, &marker).await;
    terminate(child.as_mut(), Duration::ZERO)
        .await
        .expect("kill the tree");
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("the tree should die")
        .expect("wait");
    assert!(!status.success());
    assert_never_created(&marker, Duration::from_millis(1500)).await;
}

#[tokio::test]
async fn killing_a_tree_of_one_process_succeeds() {
    let dir = tempfile::tempdir().expect("scratch dir");
    // On macOS the leader can be killed ahead of its group, which can then
    // be empty when its own turn comes (#1446).
    for round in 0..50 {
        let leader = [Leader::Session, Leader::Group][round % 2];
        let script = "echo started; exec sleep 30";
        let mut child = spawn(leader, script, &dir.path().join("m")).await;
        terminate(child.as_mut(), Duration::ZERO)
            .await
            .expect("kill the tree");
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the process should die")
            .expect("wait");
        assert_eq!(status.signal(), Some(9), "{leader:?}, {round}: {status:?}");
    }
}

/// A shell that waits for the newest process of its group and then goes on.
/// The background jobs put time between the two on a system that signals a
/// group's processes one after another, the newest first, as macOS does (#863).
const WAITING_SHELL: &str = "for job in 1 2 3 4 5 6 7 8 9 10; do sleep 30 & done; \
    sh -c 'echo started; exec sleep 30'";

#[tokio::test]
async fn no_process_of_a_killed_tree_sees_another_die() {
    let dir = tempfile::tempdir().expect("scratch dir");
    // The main shell goes on to exit with the status of what it waited for.
    let main_shell = format!("{WAITING_SHELL}; exit $?");
    // A background job goes on to run its next command.
    let background_job = format!(r#"({WAITING_SHELL}; touch "$MARKER") & wait"#);
    // 200 trees that are terminated, four at a time, and 50 that are dropped.
    for round in 0..50 {
        let marker = dir.path().join(format!("{round}-dropped"));
        drop(spawn(Leader::Group, &background_job, &marker).await);
        let mut trees = JoinSet::new();
        for leader in [Leader::Session, Leader::Group] {
            for script in [main_shell.clone(), background_job.clone()] {
                let marker = dir.path().join(format!("{round}-{}", trees.len()));
                trees.spawn(async move {
                    let mut child = spawn(leader, &script, &marker).await;
                    terminate(child.as_mut(), Duration::ZERO)
                        .await
                        .expect("kill the tree");
                    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
                        .await
                        .expect("the tree should die")
                        .expect("wait");
                    assert_eq!(status.signal(), Some(9), "{leader:?}, {round}: {status:?}");
                });
            }
        }
        trees.join_all().await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let survivors = std::fs::read_dir(dir.path()).expect("list markers").count();
    assert_eq!(survivors, 0, "background jobs that outlived their trees");
}
