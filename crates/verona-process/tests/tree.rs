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

/// Who kills a measured tree.
#[derive(Clone, Copy, Debug)]
enum Order {
    /// `terminate`, the code under test.
    Verona,
    /// The order before #1446: stop the group, then kill it.
    StopThenKill,
}

/// Write a line that shows in the log of a passing test too.
fn report(line: &str) {
    use std::io::Write as _;
    writeln!(std::io::stderr(), "measure #1446: {line}").expect("stderr");
}

/// Kill trees of each kind in `kinds` in turn, eight at a time, until there
/// are `trees` of them or `limit` has passed. Reports how they ended and
/// returns how many main shells did not end by `SIGKILL`, and how many
/// processes ran their next command.
async fn measure(
    name: &str,
    order: Order,
    kinds: &[(Leader, &str)],
    trees: usize,
    limit: Duration,
) -> (usize, usize) {
    let dir = tempfile::tempdir().expect("scratch dir");
    let started = tokio::time::Instant::now();
    let mut ended = std::collections::BTreeMap::<String, usize>::new();
    let mut running = JoinSet::new();
    let (mut next, mut wrong) = (0, 0);
    loop {
        while running.len() < 8 && next < trees && started.elapsed() < limit {
            let (leader, script) = kinds[next % kinds.len()];
            let (script, marker) = (script.to_owned(), dir.path().join(next.to_string()));
            next += 1;
            running.spawn(async move {
                let mut child = spawn(leader, &script, &marker).await;
                match order {
                    Order::Verona => terminate(child.as_mut(), Duration::ZERO)
                        .await
                        .expect("kill the tree"),
                    Order::StopThenKill => {
                        use rustix::process::{Pid, Signal, kill_process_group};
                        let id = child.id().expect("a running leader");
                        let group = Pid::from_raw(i32::try_from(id).expect("a process ID"))
                            .expect("a process ID");
                        kill_process_group(group, Signal::STOP).expect("stop the tree");
                        kill_process_group(group, Signal::KILL).expect("kill the tree");
                    }
                }
                let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
                    .await
                    .expect("the tree should die")
                    .expect("wait");
                // The group is dead, so dropping the child need not kill it.
                drop(child.into_inner());
                (leader, status)
            });
        }
        let Some(tree) = running.join_next().await else {
            break;
        };
        let (leader, status) = tree.expect("join");
        wrong += usize::from(status.signal() != Some(9));
        let end = match status.signal() {
            Some(signal) => format!("{leader:?} by signal {signal}"),
            None => format!("{leader:?} with status {:?}", status.code()),
        };
        *ended.entry(end).or_default() += 1;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ran_on = std::fs::read_dir(dir.path()).expect("list markers").count();
    let seconds = started.elapsed().as_secs();
    report(&format!(
        "{name}: {next} trees in {seconds} s; ended: {ended:?}; ran their next command: {ran_on}"
    ));
    (wrong, ran_on)
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "this temporary test tells its own second run what to do (#1446)"
)]
async fn no_process_of_a_killed_tree_sees_another_die() {
    // Ten jobs whose parent has exited, so launchd has adopted them. Each can
    // orphan the group when it dies, while the older ones are still stopped.
    let adopted = "for job in 1 2 3 4 5 6 7 8 9 10; do (sleep 30 &); done; \
        sh -c 'echo started; exec sleep 30'; exit $?";
    let adopted = [(Leader::Group, adopted)];
    // Background jobs that a SIGCONT would set going again.
    let ignores = format!(r#"(trap '' HUP; {WAITING_SHELL}; touch "$MARKER") & wait"#);
    let handles = format!(r#"(trap : HUP; {WAITING_SHELL}; touch "$MARKER") & wait"#);
    let keeps_on = [(Leader::Group, &*ignores), (Leader::Group, &*handles)];
    let short = Duration::from_secs(20);
    let long = Duration::from_secs(600);

    // The sessions of the harness and of launchd. The issue needs them equal.
    let ids = r#"echo started; python3 -c 'import os; print("measure #1446: session of the harness %d, of process 1 %d" % (os.getsid(0), os.getsid(1)))' >&2"#;
    let dir = tempfile::tempdir().expect("scratch dir");
    let mut child = spawn(Leader::Group, ids, &dir.path().join("m")).await;
    child.wait().await.expect("wait");

    // The second run of this test, in a session of its own.
    if std::env::var_os("MEASURE_OWN_SESSION").is_some() {
        let name = "own session, adopted jobs, the order of the fix";
        let (wrong, _) = measure(name, Order::Verona, &adopted, 500, short).await;
        let name = "own session, jobs that ignore or handle SIGHUP, the order of the fix";
        let (also_wrong, ran_on) = measure(name, Order::Verona, &keeps_on, 500, short).await;
        assert_eq!(
            (wrong, also_wrong, ran_on),
            (0, 0, 0),
            "in a session of its own"
        );
        return;
    }

    // For comparison. These cannot fail the test.
    let name = "adopted jobs, the order before the fix";
    measure(name, Order::StopThenKill, &adopted, 500, short).await;
    let name = "adopted jobs, the order of the fix";
    measure(name, Order::Verona, &adopted, 1500, 2 * short).await;
    let name = "jobs that ignore or handle SIGHUP, the order before the fix";
    measure(name, Order::StopThenKill, &keeps_on, 500, short).await;
    let name = "jobs that ignore or handle SIGHUP, the order of the fix";
    measure(name, Order::Verona, &keeps_on, 500, short).await;

    // Verona in a terminal is not in launchd's session. Run this test again
    // in a session of its own, which the shell starts and the test takes over.
    let test = std::env::current_exe().expect("this test's path");
    let again = format!(
        "echo started; MEASURE_OWN_SESSION=1 exec '{}' --exact \
         no_process_of_a_killed_tree_sees_another_die --nocapture >&2",
        test.display()
    );
    let mut own = spawn(Leader::Session, &again, &dir.path().join("m")).await;
    let own = own.wait().await.expect("wait");

    // The main shell goes on to exit with the status of what it waited for.
    let main_shell = format!("{WAITING_SHELL}; exit $?");
    // A background job goes on to run its next command.
    let background_job = format!(r#"({WAITING_SHELL}; touch "$MARKER") & wait"#);
    let tested = [
        (Leader::Session, main_shell.as_str()),
        (Leader::Session, &background_job),
        (Leader::Group, &main_shell),
        (Leader::Group, &background_job),
    ];
    let name = "the trees of the test";
    let (wrong, ran_on) = measure(name, Order::Verona, &tested, 6000, long).await;
    assert_eq!(wrong, 0, "main shells that SIGKILL did not end");
    assert_eq!(ran_on, 0, "background jobs that outlived their trees");
    assert!(
        own.success(),
        "the measurement in a session of its own failed"
    );
}
