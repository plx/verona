//! Tokio children in a process tree of their own (#751).
#![cfg(unix)]
#![cfg(test)]

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::ChildStdout;
use tokio::task::JoinSet;
use verona_process::{ChildWrapper, CommandWrap, Leader, main_process_exited, terminate, wrap};

/// Spawn `sh -c script` in a tree led as `leader`, with `MARKER` set to
/// `marker`, once the script has printed `started`.
async fn spawn(leader: Leader, script: &str, marker: &Path) -> Box<dyn ChildWrapper> {
    spawn_with_output(leader, script, marker).await.0
}

/// [`spawn`], with the rest of the script's output. That ends once every
/// process of the tree is gone.
async fn spawn_with_output(
    leader: Leader,
    script: &str,
    marker: &Path,
) -> (Box<dyn ChildWrapper>, Lines<BufReader<ChildStdout>>) {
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
    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("the script should start")
        .expect("read stdout");
    assert_eq!(line.as_deref(), Some("started"));
    (child, lines)
}

/// Check that no process holds `output`, which every process of a tree does.
async fn assert_all_gone(mut output: Lines<BufReader<ChildStdout>>) {
    let line = tokio::time::timeout(Duration::from_secs(10), output.next_line())
        .await
        .expect("a process outlived its tree")
        .expect("read stdout");
    assert_eq!(line, None);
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
async fn terminate_gives_the_tree_a_grace_period() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let marker = dir.path().join("cleaned");
    let mut child = spawn(
        Leader::Group,
        r#"trap 'touch "$MARKER"; exit 0' TERM; echo started; while :; do sleep 0.05; done"#,
        &marker,
    )
    .await;
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the group may already be empty when the final kill runs"
    )]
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

#[tokio::test]
async fn killing_a_tree_that_has_ended_succeeds() {
    let dir = tempfile::tempdir().expect("scratch dir");
    for leader in [Leader::Session, Leader::Group] {
        // It still runs when the wait begins.
        let script = "echo started; sleep 0.1; exit 3";
        let mut child = spawn(leader, script, &dir.path().join("m")).await;
        main_process_exited(child.as_mut()).await.expect("exit");
        // Its main process still belongs to the group until it is reaped.
        terminate(child.as_mut(), Duration::ZERO)
            .await
            .expect("nothing is left to kill");
        assert_eq!(child.wait().await.expect("wait").code(), Some(3));
    }
}

/// A shell that waits for the newest process of its group and then goes on.
/// The background jobs put time between the two on a system that signals a
/// group's processes one after another, the newest first, as macOS does (#863).
const WAITING_SHELL: &str = "for job in 1 2 3 4 5 6 7 8 9 10; do sleep 30 & done; \
    sh -c 'echo started; exec sleep 30'";

/// A shell that starts a background job and another shell, which does the
/// same, 100 times in all. So the newest process is always about to start the
/// next one. A system that lists the processes of a group before it signals
/// them, as macOS does, can miss that one (#1430).
const STARTING_SHELL: &str = "start() { [ $1 -lt 100 ] || exec sleep 30; \
    sleep 30 & (start $(($1 + 1))); }; start 0; wait";

#[tokio::test]
async fn no_process_of_a_killed_tree_sees_another_die() {
    let dir = tempfile::tempdir().expect("scratch dir");
    // The main shell goes on to exit with the status of what it waited for.
    let main_shell = format!("{WAITING_SHELL}; exit $?");
    // A background job goes on to run its next command.
    let background_job = format!(r#"({WAITING_SHELL}; touch "$MARKER") & wait"#);
    // Processes that are starting others when they are killed.
    let starting = format!("echo started; {STARTING_SHELL}");
    // 300 trees that are terminated, six at a time, and 100 that are dropped.
    for round in 0..50 {
        for script in [&background_job, &starting] {
            let marker = dir.path().join(format!("{round}-dropped"));
            let (child, output) = spawn_with_output(Leader::Group, script, &marker).await;
            drop(child);
            assert_all_gone(output).await;
        }
        let mut trees = JoinSet::new();
        for leader in [Leader::Session, Leader::Group] {
            for script in [main_shell.clone(), background_job.clone(), starting.clone()] {
                let marker = dir.path().join(format!("{round}-{}", trees.len()));
                trees.spawn(async move {
                    let (mut child, output) = spawn_with_output(leader, &script, &marker).await;
                    terminate(child.as_mut(), Duration::ZERO)
                        .await
                        .expect("kill the tree");
                    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
                        .await
                        .expect("the tree should die")
                        .expect("wait");
                    assert_eq!(status.signal(), Some(9), "{leader:?}, {round}: {status:?}");
                    assert_all_gone(output).await;
                });
            }
        }
        trees.join_all().await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let survivors = std::fs::read_dir(dir.path()).expect("list markers").count();
    assert_eq!(survivors, 0, "background jobs that outlived their trees");
}

#[tokio::test]
async fn no_process_outlives_a_tree_whose_main_process_has_exited() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let script = format!("({STARTING_SHELL}) & echo started; exit 3");
    for round in 0..150 {
        let leader = [Leader::Session, Leader::Group][round % 2];
        let (mut child, output) = spawn_with_output(leader, &script, &dir.path().join("m")).await;
        let status = match round % 3 {
            0 => {
                main_process_exited(child.as_mut()).await.expect("exit");
                terminate(child.as_mut(), Duration::ZERO)
                    .await
                    .expect("kill the tree");
                child.wait().await.expect("wait")
            }
            // Waiting kills the tree too, and so does trying to wait.
            1 => child.wait().await.expect("wait"),
            _ => loop {
                if let Some(status) = child.try_wait().expect("try to wait") {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            },
        };
        assert_eq!(status.code(), Some(3), "{round}");
        assert_all_gone(output).await;
        drop(child);
    }
}

/// The system can give the ID of a reaped process to another one, and a group
/// has the ID of its main process.
#[tokio::test]
async fn a_tree_is_not_signalled_once_its_main_process_has_been_reaped() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let script = r#"(while [ ! -e "$MARKER" ]; do sleep 0.01; done; echo alive) & echo started"#;
    for only_dropped in [false, true] {
        let marker = dir.path().join(format!("{only_dropped}"));
        let (mut child, mut output) = spawn_with_output(Leader::Group, script, &marker).await;
        // Past the layer that would kill the background job first.
        child.inner_mut().wait().await.expect("reap");
        if !only_dropped {
            child.signal(15).expect_err("a signal");
            child.start_kill().expect_err("a kill");
            terminate(child.as_mut(), Duration::from_secs(1))
                .await
                .expect_err("a kill with a grace period");
        }
        drop(child);
        std::fs::write(&marker, "").expect("create the marker");
        let line = tokio::time::timeout(Duration::from_secs(10), output.next_line())
            .await
            .expect("the background job should go on")
            .expect("read stdout");
        assert_eq!(line.as_deref(), Some("alive"), "{only_dropped}");
    }
}

/// A harness that was started with `SIGCHLD` blocked is never told that a
/// child has exited. Perl starts one of the tests above like that.
#[tokio::test]
async fn an_exit_is_noticed_although_sigchld_is_blocked() {
    let script = r#"echo started; command -v perl > /dev/null || { echo no Perl; exit; }
        exec perl -MPOSIX -e 'sigprocmask(SIG_BLOCK, POSIX::SigSet->new(SIGCHLD)); exec @ARGV' \
            "$MARKER" --exact killing_a_tree_that_has_ended_succeeds"#;
    let test = std::env::current_exe().expect("the path of this test");
    let (_child, mut output) = spawn_with_output(Leader::Group, script, &test).await;
    let passed = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = output.next_line().await.expect("read stdout") {
            if line == "no Perl" || line.contains(" 1 passed") {
                return true;
            }
        }
        false
    });
    assert!(passed.await.expect("the exit should be noticed"));
}

#[tokio::test]
async fn the_kill_of_a_child_ends_its_tree_and_reaps_it() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let script = format!("echo started; {STARTING_SHELL}");
    for leader in [Leader::Session, Leader::Group] {
        let (mut child, output) = spawn_with_output(leader, &script, &dir.path().join("m")).await;
        // This is how the MCP client stops a server.
        Box::into_pin(child.kill()).await.expect("kill the tree");
        let status = child.try_wait().expect("reaped").expect("has exited");
        assert_eq!(status.signal(), Some(9), "{leader:?}: {status:?}");
        assert_all_gone(output).await;
    }
}

#[tokio::test]
async fn a_tree_ends_although_its_kill_was_cancelled() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let script = format!("echo started; {STARTING_SHELL}");
    for round in 0..50 {
        let leader = [Leader::Session, Leader::Group][round % 2];
        let (mut child, output) = spawn_with_output(leader, &script, &dir.path().join("m")).await;
        // Polled once. On macOS the kill is not at its end by then.
        let kill = terminate(child.as_mut(), Duration::ZERO);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a kill that ends at once is as good as one that is cancelled"
        )]
        let _ = tokio::time::timeout(Duration::ZERO, kill).await;
        drop(child);
        assert_all_gone(output).await;
    }
}
