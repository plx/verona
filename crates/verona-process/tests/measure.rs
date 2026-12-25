//! Measures how trees end that are starting processes when they are killed
//! (temporary, for #1430). Not for main.
#![cfg(unix)]
#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "this temporary test starts itself again as a program with several threads, and in a session of its own (#1430)"
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use rustix::process::{Pid, Signal, getsid, kill_process, kill_process_group};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::ChildStdout;
use tokio::task::JoinSet;
use tokio::time::Instant;
use verona_process::{ChildWrapper, CommandWrap, Leader, main_process_exited, terminate, wrap};

/// Write a line that shows in the log of a passing test too.
fn report(line: &str) {
    writeln!(std::io::stderr(), "measure #1430: {line}").expect("stderr");
}

/// Who kills a measured tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    /// `terminate`, the code under test.
    Verona,
    /// The order of #1446, without a repeat.
    Once,
}

/// A kind of tree.
#[derive(Clone, Copy, Debug)]
struct Kind {
    script: &'static str,
    /// Whether the main process has exited when the tree is killed.
    exits: bool,
}

/// Each process starts the next one, 100 times.
const CHAIN: Kind = Kind {
    script: "start() { [ $1 -lt 100 ] || exec sleep 30; \
        sleep 30 & (start $(($1 + 1))); }; echo started; start 0; wait",
    exits: false,
};
const EXITED: Kind = Kind {
    script: "start() { [ $1 -lt 100 ] || exec sleep 30; \
        sleep 30 & (start $(($1 + 1))); }; start 0 & echo started; exit 3",
    exits: true,
};
/// The main process starts them all.
const LOOP: Kind = Kind {
    script: "echo started; for i in 1 2 3 4 5 6 7 8 9 10; do \
        for j in 1 2 3 4 5 6 7 8 9 10; do sleep 30 & done; done; wait",
    exits: false,
};
/// The main process starts programs from several threads.
const THREADS: Kind = Kind {
    script: r#"SPAWNER=1 exec "$TEST" --exact a_program_that_starts_others --nocapture"#,
    exits: false,
};
/// The same as a child of the main process.
const JOB_THREADS: Kind = Kind {
    script: r#"SPAWNER=1 "$TEST" --exact a_program_that_starts_others --nocapture; exit 5"#,
    exits: false,
};
/// Processes that ignore or handle `SIGHUP` and would run their next command.
const IGNORES: Kind = Kind {
    script: r#"(trap '' HUP; for i in 1 2 3 4 5 6 7 8 9 10; do sleep 30 & done;
        sh -c 'echo started; exec sleep 30'; touch "$MARKER") & wait"#,
    exits: false,
};
const HANDLES: Kind = Kind {
    script: r#"(trap : HUP; for i in 1 2 3 4 5 6 7 8 9 10; do sleep 30 & done;
        sh -c 'echo started; exec sleep 30'; touch "$MARKER") & wait"#,
    exits: false,
};

/// Not a test unless `SPAWNER` is set: a program with four threads that start
/// 25 processes each.
#[test]
fn a_program_that_starts_others() {
    if std::env::var_os("SPAWNER").is_none() {
        return;
    }
    let mut stdout = std::io::stdout();
    writeln!(stdout, "started").expect("stdout");
    stdout.flush().expect("stdout");
    let threads = [0; 4].map(|_| {
        std::thread::spawn(|| {
            let children = [0; 25].map(|_| {
                std::process::Command::new("/bin/sleep")
                    .arg("30")
                    .spawn()
                    .expect("start sleep")
            });
            for mut child in children {
                child.wait().expect("wait");
            }
        })
    });
    for thread in threads {
        thread.join().expect("join");
    }
}

/// Spawn `kind`, once its first process has printed `started`.
async fn spawn(
    leader: Leader,
    kind: Kind,
    marker: &Path,
) -> (Box<dyn ChildWrapper>, Lines<BufReader<ChildStdout>>) {
    let test = std::env::current_exe().expect("this test's path");
    let mut command = CommandWrap::with_new("/bin/sh", |command| {
        command
            .args(["-c", kind.script])
            .env("MARKER", marker)
            .env("TEST", test)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
    });
    wrap(&mut command, leader);
    let mut child = command.spawn().expect("spawn");
    let mut lines = BufReader::new(child.stdout().take().expect("stdout")).lines();
    // The test harness of the program with threads prints a few lines first.
    while let Some(line) = tokio::time::timeout(Duration::from_secs(20), lines.next_line())
        .await
        .expect("the script should start")
        .expect("read stdout")
    {
        if line.ends_with("started") {
            return (child, lines);
        }
    }
    panic!("the script ended early");
}

/// How a tree ended.
struct Ended {
    status: String,
    /// Whether a process held the output 500 ms after the main process ended.
    outlived: bool,
    /// How long the kill took.
    kill: Duration,
}

async fn kill(leader: Leader, kind: Kind, order: Order, delay: Duration, marker: &Path) -> Ended {
    let (mut child, mut output) = spawn(leader, kind, marker).await;
    if kind.exits {
        main_process_exited(child.as_mut()).await.expect("exit");
    }
    tokio::time::sleep(delay).await;
    let started = Instant::now();
    let mut failed = String::new();
    if order == Order::Verona {
        if let Err(error) = terminate(child.as_mut(), Duration::ZERO).await {
            failed = format!(", kill failed: {error}");
        }
    } else {
        let id = child.id().expect("a leader that is not reaped");
        let group = Pid::from_raw(i32::try_from(id).expect("a process ID")).expect("a process ID");
        let _ = kill_process_group(group, Signal::STOP);
        if getsid(Some(group)) == Ok(Pid::INIT) {
            let _ = kill_process(group, Signal::KILL);
        }
        let _ = kill_process_group(group, Signal::KILL);
    }
    let kill = started.elapsed();
    main_process_exited(child.as_mut()).await.expect("exit");
    let outlived = tokio::time::timeout(Duration::from_millis(500), async {
        while output.next_line().await.expect("read stdout").is_some() {}
    })
    .await
    .is_err();
    // A tree that was killed once is killed for good before it is reaped.
    if order == Order::Once {
        let _ = terminate(child.as_mut(), Duration::ZERO).await;
    }
    let status = child.wait().await.expect("wait");
    let status = match status.signal() {
        Some(signal) => format!("{leader:?} by signal {signal}{failed}"),
        None => format!("{leader:?} with status {:?}{failed}", status.code()),
    };
    Ended {
        status,
        outlived,
        kill,
    }
}

/// How the trees that were killed in one way ended.
#[derive(Default)]
struct Tally {
    trees: usize,
    outlived: usize,
    ran_on: usize,
    ended: BTreeMap<String, usize>,
    kills: Vec<Duration>,
}

/// Kill `trees` trees of `kind`, four at a time, or as many as fit in 80
/// seconds, in turn in the one way and in the other. Returns how many outlived
/// the kill of `terminate`.
async fn measure(name: &str, kind: Kind, trees: usize) -> usize {
    const ORDERS: [Order; 2] = [Order::Once, Order::Verona];
    let dir = tempfile::tempdir().expect("scratch dir");
    let started = Instant::now();
    let mut running = JoinSet::new();
    let mut tallies = <[Tally; 2]>::default();
    let mut next = 0;
    loop {
        while running.len() < 4 && next < trees && started.elapsed() < Duration::from_secs(80) {
            let leader = [Leader::Session, Leader::Group][next % 2];
            let way = next / 2 % 2;
            // The kill comes from 0 to 19 ms after the start.
            let delay = Duration::from_millis(u64::try_from(next / 4 % 20).expect("small"));
            let marker = dir.path().join(format!("{way}-{next}"));
            running
                .spawn(async move { (way, kill(leader, kind, ORDERS[way], delay, &marker).await) });
            next += 1;
        }
        let Some(tree) = running.join_next().await else {
            break;
        };
        let (way, tree) = tree.expect("join");
        let tally = &mut tallies[way];
        tally.trees += 1;
        tally.outlived += usize::from(tree.outlived);
        *tally.ended.entry(tree.status).or_default() += 1;
        tally.kills.push(tree.kill);
    }
    for marker in std::fs::read_dir(dir.path()).expect("list markers") {
        let marker = marker.expect("marker").file_name();
        let way = usize::from(!marker.to_string_lossy().starts_with("0-"));
        tallies[way].ran_on += 1;
    }
    for (order, tally) in ORDERS.iter().zip(&mut tallies) {
        tally.kills.sort();
        let last = tally.kills.len().saturating_sub(1);
        let at = |percent: usize| {
            let kill = tally.kills.get((last * percent).div_ceil(100));
            kill.copied().unwrap_or_default()
        };
        report(&format!(
            "{name}, {order:?}: {} trees; outlived their kill: {}; \
             ran their next command: {}; ended: {:?}; \
             the kill took {:?} (median), {:?} (99%), {:?} (longest)",
            tally.trees,
            tally.outlived,
            tally.ran_on,
            tally.ended,
            at(50),
            at(99),
            at(100),
        ));
    }
    tallies[1].outlived
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measure_trees_that_are_starting_processes() {
    let own = std::env::var_os("MEASURE_OWN_SESSION").is_some();
    let place = if own {
        "own session"
    } else {
        "session of the job"
    };
    report(&format!(
        "{place}: the session is {:?}, that of process 1 is {:?}",
        getsid(None),
        // Not on Linux, where process 1 of a container can have session 0.
        cfg!(target_vendor = "apple").then(|| getsid(Some(Pid::INIT)))
    ));

    // What a kill of a group says whose only process has exited.
    let ended = Kind {
        script: "echo started; exit 3",
        exits: true,
    };
    let dir = tempfile::tempdir().expect("scratch dir");
    let (mut child, _output) = spawn(Leader::Group, ended, &dir.path().join("m")).await;
    main_process_exited(child.as_mut()).await.expect("exit");
    let id = child.id().expect("a leader that is not reaped");
    let group = Pid::from_raw(i32::try_from(id).expect("a process ID")).expect("a process ID");
    report(&format!(
        "{place}: SIGKILL to a group whose only process has exited: {:?}; terminate: {:?}",
        kill_process_group(group, Signal::KILL),
        terminate(child.as_mut(), Duration::ZERO).await
    ));
    child.wait().await.expect("wait");

    let mut outlived = 0;
    for (name, kind) in [
        ("each process starts the next", CHAIN),
        ("the same after the main shell has exited", EXITED),
        ("the main shell starts them all", LOOP),
        ("main program starts processes from 4 threads", THREADS),
        ("its child starts processes from 4 threads", JOB_THREADS),
        ("jobs that ignore SIGHUP", IGNORES),
        ("jobs that handle SIGHUP", HANDLES),
    ] {
        let name = format!("{place}: {name}");
        outlived += measure(&name, kind, 1600).await;
    }

    let mut again = None;
    if !own {
        // Verona in a terminal is not in launchd's session. Run this test
        // again in a session of its own.
        let run = Kind {
            script: r#"echo started; MEASURE_OWN_SESSION=1 exec "$TEST" --exact \
                measure_trees_that_are_starting_processes --nocapture"#,
            exits: false,
        };
        let (mut child, _output) = spawn(Leader::Session, run, &dir.path().join("m")).await;
        again = Some(child.wait().await.expect("wait"));
    }
    assert_eq!(outlived, 0, "{place}: trees that outlived their kill");
    assert!(
        again.is_none_or(|status| status.success()),
        "the measurement in a session of its own failed"
    );
}
