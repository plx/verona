//! Blocking runs: output, timeouts and the process tree (#751).
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests build the std commands that verona_process::run takes, check for perl with a short run, and join the thread that runs a command; one test reads from its environment that it plays the host"
)]

use std::error::Error;
use std::io::{Read as _, Write as _};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tokio::time::Instant;
use verona_process::{RunError, run};

const MINUTE: Duration = Duration::from_secs(60);

/// `sh -c script` with null stdin and both output streams piped.
fn sh(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Wait long enough for a surviving process to create `marker`, then check
/// that it did not.
fn assert_never_created(marker: &Path, after: Duration) {
    thread::sleep(after);
    assert!(
        !marker.exists(),
        "a process outlived the run and wrote {}",
        marker.display()
    );
}

#[test]
fn captures_both_streams_and_the_status() {
    let output = run(sh("echo out; echo err >&2; exit 3"), None).expect("run");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout, b"out\n");
    assert_eq!(output.stderr, b"err\n");
}

#[test]
fn a_stream_that_is_not_piped_is_empty() {
    let mut command = sh("echo out; echo err >&2");
    command.stderr(Stdio::null());
    let output = run(command, Some(Duration::from_secs(10))).expect("run");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"out\n");
    assert_eq!(output.stderr, b"");
}

#[test]
fn stdin_can_be_a_file() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let input = dir.path().join("input");
    std::fs::write(&input, "from a file").expect("write input");
    let mut command = sh("cat");
    command.stdin(std::fs::File::open(&input).expect("open input"));
    let output = run(command, None).expect("run");
    assert_eq!(output.stdout, b"from a file");
}

#[test]
fn a_missing_program_is_a_spawn_error() {
    let error = run(Command::new("verona-no-such-program"), None).expect_err("spawn fails");
    match error {
        RunError::Spawn(source) => assert_eq!(source.kind(), std::io::ErrorKind::NotFound),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn a_timeout_kills_a_grandchild_and_keeps_the_output() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let marker = dir.path().join("survived");
    // The subshell is a child of the shell, and its `sleep` and `touch` are
    // grandchildren.
    let mut command = sh(r#"(sleep 1; touch "$MARKER") & echo started; sleep 30"#);
    command.env("MARKER", &marker);
    let started = Instant::now();
    let error = run(command, Some(Duration::from_millis(300))).expect_err("times out");
    assert!(started.elapsed() < Duration::from_secs(5), "{error:?}");
    let RunError::TimedOut { timeout, output } = error else {
        panic!("unexpected error: {error:?}");
    };
    assert_eq!(timeout, Duration::from_millis(300));
    assert_eq!(output.stdout, b"started\n");
    assert_eq!(output.status.signal(), Some(9), "{:?}", output.status);
    assert_never_created(&marker, Duration::from_millis(1500));
}

#[test]
fn a_stopped_command_is_still_running() {
    let error = run(
        sh("kill -STOP $$; echo resumed"),
        Some(Duration::from_millis(300)),
    )
    .expect_err("times out");
    assert!(matches!(error, RunError::TimedOut { .. }), "{error:?}");

    // Without a timeout, the run waits until another process resumes it. That
    // process keeps trying, in case the shell stops only after the first try.
    let dir = tempfile::tempdir().expect("scratch dir");
    let resumed = dir.path().join("resumed");
    let mut command = sh(r#"
        (sleep 0.5; touch "$RESUMED"; while kill -CONT $$; do sleep 0.1; done) &
        kill -STOP $$
        [ -e "$RESUMED" ] && echo resumed
    "#);
    command.env("RESUMED", &resumed);
    let output = run(command, None).expect("run");
    assert!(output.status.success(), "{:?}", output.status);
    assert_eq!(output.stdout, b"resumed\n");
}

#[test]
fn a_zero_timeout_still_kills_the_command() {
    let started = Instant::now();
    let error = run(sh("sleep 30"), Some(Duration::ZERO)).expect_err("times out");
    assert!(matches!(error, RunError::TimedOut { .. }), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn background_jobs_do_not_outlive_the_command() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let marker = dir.path().join("survived");
    let mut command = sh(r#"(sleep 1; touch "$MARKER") & echo done"#);
    command.env("MARKER", &marker);
    let started = Instant::now();
    let output = run(command, None).expect("run");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"done\n");
    // The background job holds stdout open; the run must not wait for it.
    assert!(started.elapsed() < Duration::from_millis(900));
    assert_never_created(&marker, Duration::from_millis(1500));
}

#[test]
fn no_process_outlives_a_tree_that_is_starting_processes() {
    // As in `STARTING_SHELL` in tests/tree.rs: the newest process is always
    // about to start the next one, which a single kill can miss on macOS.
    let starting = "start() { [ $1 -lt 100 ] || exec sleep 30; \
        sleep 30 & (start $(($1 + 1))); }; start 0; wait";
    // The main process is killed, or has exited when its background job is.
    let timed_out = format!("echo started; {starting}");
    let completed = format!("({starting}) & echo started");
    for _ in 0..20 {
        for (script, timeout) in [
            (&timed_out, Duration::from_millis(20)),
            (&completed, MINUTE),
        ] {
            // Every process of the tree holds the write end of this pipe.
            let (mut reader, writer) = std::io::pipe().expect("pipe");
            let mut command = sh(script);
            command.stderr(writer);
            let result = run(command, Some(timeout));
            let output = match &result {
                Ok(output) | Err(RunError::TimedOut { output, .. }) => output,
                Err(error) => panic!("unexpected error: {error:?}"),
            };
            assert_eq!(result.is_ok(), timeout == MINUTE, "{result:?}");
            assert_eq!(output.stdout, b"started\n");
            // `run` has dropped the command, and the write end with it.
            let (gone, all_gone) = mpsc::channel();
            thread::spawn(move || gone.send(std::io::copy(&mut reader, &mut std::io::sink())));
            all_gone
                .recv_timeout(Duration::from_secs(10))
                .expect("a process outlived its tree")
                .expect("read");
        }
    }
}

#[test]
fn a_pipe_held_outside_the_tree_stops_capture_after_a_grace_period() {
    // `setsid` would be clearer, but it is not installed everywhere, so the
    // escaped process starts a session of its own through Perl where Perl
    // exists, and the test is skipped where it does not.
    if Command::new("perl").arg("-v").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().expect("scratch dir");
    // The shell exits only once the escaped process has left the group, so
    // the kill that follows cannot reach it.
    let mut command = sh(r#"
        perl -e 'use POSIX; setsid(); open(my $f, ">", $ENV{READY}); close($f); sleep 3' &
        while [ ! -e "$READY" ]; do sleep 0.01; done
        echo started
    "#);
    command.env("READY", dir.path().join("ready"));
    let started = Instant::now();
    let output = run(command, None).expect("run");
    let elapsed = started.elapsed();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"started\n");
    // Capture waited out its grace period for the held pipe, then stopped.
    assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

#[test]
fn a_process_outside_the_tree_cannot_keep_filling_the_capture() {
    if Command::new("perl").arg("-v").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().expect("scratch dir");
    let closed = dir.path().join("closed");
    // The escaped process writes to stdout, about 500 bytes a millisecond,
    // until a write fails. Then it records how many bytes got through. It
    // gives up after 10 seconds without recording anything.
    let mut command = sh(r#"
        perl -e '
            use POSIX;
            setsid();
            $SIG{PIPE} = "IGNORE";
            open(my $f, ">", $ENV{READY}); close($f);
            my ($written, $end) = (0, time + 10);
            while (time < $end) {
                my $n = syswrite(STDOUT, "x" x 512);
                if (!defined $n) {
                    open(my $g, ">", "$ENV{CLOSED}.tmp"); print $g $written; close($g);
                    rename("$ENV{CLOSED}.tmp", $ENV{CLOSED});
                    exit 0;
                }
                $written += $n;
                select(undef, undef, undef, 0.001);
            }
        ' &
        while [ ! -e "$READY" ]; do sleep 0.01; done
        echo started
    "#);
    command
        .env("READY", dir.path().join("ready"))
        .env("CLOSED", &closed);
    let started = Instant::now();
    let output = run(command, None).expect("run");
    let elapsed = started.elapsed();
    assert!(output.status.success());
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    // The shell's line and the escaped process's bytes, in some order.
    let mut stdout = output.stdout;
    let at = stdout
        .windows(8)
        .position(|line| line == b"started\n")
        .expect("the shell's line");
    stdout.drain(at..at + 8);
    assert!(stdout.iter().all(|&byte| byte == b'x'));
    let captured = stdout.len();

    // Once the grace period is over, capture closes the pipe instead of
    // reading it into a buffer that no one returns, so the writes fail.
    let deadline = Instant::now() + Duration::from_secs(5);
    let written = loop {
        if let Ok(text) = std::fs::read_to_string(&closed) {
            break text.trim().parse::<usize>().expect("byte count");
        }
        assert!(
            Instant::now() < deadline,
            "capture kept reading a pipe held outside the tree"
        );
        thread::sleep(Duration::from_millis(10));
    };
    // What got through but was not returned is at most what the pipe holds
    // and one more read, not what the process could write in 10 seconds.
    assert!(
        written >= captured,
        "{written} written, {captured} captured"
    );
    assert!(
        written - captured < 1 << 20,
        "{written} written, {captured} captured"
    );
}

#[test]
fn capture_lets_go_of_a_silent_pipe_held_outside_the_tree() {
    if Command::new("perl").arg("-v").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().expect("scratch dir");
    let (go, outcome) = (dir.path().join("go"), dir.path().join("outcome"));
    // The escaped process holds stdout without writing until the test tells
    // it to. Then it writes once and records whether the write went through.
    // It gives up after 10 seconds without recording anything.
    let mut command = sh(r#"
        perl -e '
            use POSIX;
            setsid();
            $SIG{PIPE} = "IGNORE";
            open(my $f, ">", $ENV{READY}); close($f);
            my $end = time + 10;
            until (-e $ENV{GO}) {
                exit 1 if time > $end;
                select(undef, undef, undef, 0.01);
            }
            my $outcome = defined(syswrite(STDOUT, "x")) ? "written"
                : $! == EPIPE ? "EPIPE" : "failed: $!";
            open(my $g, ">", "$ENV{OUTCOME}.tmp"); print $g $outcome; close($g);
            rename("$ENV{OUTCOME}.tmp", $ENV{OUTCOME});
        ' &
        while [ ! -e "$READY" ]; do sleep 0.01; done
        echo started
    "#);
    command
        .env("READY", dir.path().join("ready"))
        .env("GO", &go)
        .env("OUTCOME", &outcome);
    let output = run(command, None).expect("run");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"started\n");

    // When capture stopped, the thread reading stdout was woken, so it can
    // close the read end without waiting for the escaped process to write.
    // Give it a moment to run, then have the process write for the first
    // time since the command exited. A reader still blocked in `read` would
    // take that write, so it would go through.
    thread::sleep(Duration::from_millis(250));
    std::fs::write(&go, "").expect("tell the process to write");
    let deadline = Instant::now() + Duration::from_secs(5);
    let outcome = loop {
        if let Ok(text) = std::fs::read_to_string(&outcome) {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "the escaped process should record its write"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(outcome, "EPIPE", "capture kept the pipe's read end open");
}

#[test]
fn the_command_leads_a_process_group_in_the_harness_session() {
    use rustix::process::{Pid, getpgid, getsid};

    let dir = tempfile::tempdir().expect("scratch dir");
    let pid_file = dir.path().join("pid");
    let mut command = sh(r#"echo $$ > "$PID_FILE.tmp"; mv "$PID_FILE.tmp" "$PID_FILE"; sleep 5"#);
    command.env("PID_FILE", &pid_file);
    let running = thread::spawn(move || run(command, Some(Duration::from_secs(20))));

    let deadline = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            break text.trim().parse::<i32>().expect("pid");
        }
        assert!(Instant::now() < deadline, "the script should start");
        thread::sleep(Duration::from_millis(10));
    };
    let pid = Pid::from_raw(pid).expect("nonzero pid");
    assert_eq!(getpgid(Some(pid)).expect("pgid"), pid);
    assert_eq!(
        getsid(Some(pid)).expect("child session"),
        getsid(None).expect("own session")
    );
    let output = running.join().expect("join").expect("run");
    assert!(output.status.success());
}

#[test]
fn debug_output_does_not_show_what_the_command_wrote() {
    let error = run(
        sh("echo secret-value; sleep 30"),
        Some(Duration::from_millis(200)),
    )
    .expect_err("times out");
    let RunError::TimedOut { output, .. } = &error else {
        panic!("unexpected error: {error:?}");
    };
    assert_eq!(output.stdout, b"secret-value\n");
    assert!(!format!("{error:?}").contains("secret-value"));
    assert!(!error.to_string().contains("secret-value"));
}

/// Whether the system keeps the exit status for a host that ignores `SIGCHLD`
/// only because its launcher does. macOS does. Linux does not.
const KEEPS_STATUS: bool = cfg!(target_vendor = "apple");

/// Whether this is a host whose launcher ignores `SIGCHLD`. If not, this runs
/// the test `name` again as that host and checks that it passes. Python starts
/// it, so that the other tests keep the signal's default.
fn plays_the_host(name: &str) -> Result<bool, Box<dyn Error>> {
    const HOST: &str = "SIGCHLD_TEST_HOST";
    if std::env::var_os(HOST).is_some() {
        return Ok(true);
    }
    let mut launcher = Command::new("python3");
    launcher
        .arg("-c")
        .arg(
            "import os, signal, sys
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
os.execv(sys.argv[1], sys.argv[1:])",
        )
        .arg(std::env::current_exe()?)
        .args(["--exact", name])
        .env(HOST, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let host = run(launcher, Some(MINUTE))?;
    let stdout = String::from_utf8_lossy(&host.stdout);
    assert!(stdout.contains(" 1 passed"), "{stdout}");
    Ok(false)
}

/// Check that `error` says that the exit status was lost, and why.
fn assert_status_lost(error: &RunError) {
    let text = |error: Option<&dyn Error>| error.map_or_default(ToString::to_string);
    let lost = error.source();
    assert!(
        text(lost).contains("exit status of the command was lost"),
        "{error:?}"
    );
    let no_child = std::io::Error::from(rustix::io::Errno::CHILD);
    assert_eq!(text(lost.and_then(Error::source)), no_child.to_string());
}

/// Linux reaps the main process as it ends, so the ID of its group can already
/// belong to another one (#1544). macOS does not reap it in this host, so there
/// the background process is killed as usual.
#[test]
fn a_group_whose_main_process_the_system_reaped_is_not_signalled() {
    if !plays_the_host("a_group_whose_main_process_the_system_reaped_is_not_signalled")
        .expect("run the host")
    {
        return;
    }
    for timeout in [None, Some(MINUTE)] {
        let (input, mut to_background) = std::io::pipe().expect("pipe");
        let (mut from_background, output) = std::io::pipe().expect("pipe");
        // The background process keeps the group's ID in use, so a signal to
        // the group would reach it and no other process.
        let mut command = sh("exec 3<&0; cat <&3 & exit 3");
        command.stdin(input).stdout(output);
        let result = run(command, timeout);

        // It answers only if it was not killed. If it was, this can fail.
        let sent = to_background.write_all(b"alive");
        drop(to_background);
        let mut answer = String::new();
        from_background.read_to_string(&mut answer).expect("read");
        if KEEPS_STATUS {
            assert_eq!(result.expect("run").status.code(), Some(3));
            assert_eq!(answer, "");
        } else {
            assert_status_lost(&result.expect_err("Linux keeps no status"));
            sent.expect("the background process still reads");
            assert_eq!(answer, "alive");
        }
    }
}

/// The kill at the timeout ends the main process, which Linux then reaps
/// (#1544). macOS keeps its status, so there this is a timeout as usual.
#[test]
fn a_timeout_says_that_the_status_was_lost_if_the_system_reaped_the_command() {
    if plays_the_host("a_timeout_says_that_the_status_was_lost_if_the_system_reaped_the_command")
        .expect("run the host")
    {
        let error = run(sh("sleep 30"), Some(Duration::ZERO)).expect_err("times out");
        if KEEPS_STATUS {
            assert!(matches!(error, RunError::TimedOut { .. }), "{error:?}");
        } else {
            assert_status_lost(&error);
        }
    }
}

/// A host whose launcher ignores `SIGCHLD` does what the crate documentation
/// asks for (#1540). Without that, Linux drops the status. macOS keeps it, but
/// the command starts with the signal ignored.
#[tokio::test]
async fn a_host_that_handles_sigchld_gets_the_status_although_its_launcher_ignored_it() {
    if !plays_the_host(
        "a_host_that_handles_sigchld_gets_the_status_although_its_launcher_ignored_it",
    )
    .expect("run the host")
    {
        return;
    }

    let disposition = || {
        let script = "import signal; print(signal.getsignal(signal.SIGCHLD).name); exit(3)";
        let mut command = Command::new("python3");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        run(command, None)
    };
    let ignored = disposition();
    if KEEPS_STATUS {
        let output = ignored.expect("macOS keeps the status");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"SIG_IGN\n");
    } else {
        assert_status_lost(&ignored.expect_err("Linux keeps no status"));
    }

    let child = tokio::signal::unix::SignalKind::child();
    drop(tokio::signal::unix::signal(child).expect("handle SIGCHLD"));
    let output = disposition().expect("run");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout, b"SIG_DFL\n");
}

/// Temporary. How often does a run return no output?
#[test]
fn measure_output() {
    let starting = "start() { [ $1 -lt 100 ] || exec sleep 30; \
        sleep 30 & (start $(($1 + 1))); }; start 0; wait";
    let timed_out = format!("echo started; {starting}");
    let completed = format!("({starting}) & echo started");
    for (name, script, timeout, rounds) in [
        ("timeout 20 ms", &timed_out, Duration::from_millis(20), 400),
        (
            "timeout 100 ms",
            &timed_out,
            Duration::from_millis(100),
            200,
        ),
        ("ends by itself", &completed, MINUTE, 400),
    ] {
        let (mut empty, mut slowest) = (0, Duration::ZERO);
        for _ in 0..rounds {
            let began = Instant::now();
            let output = match run(sh(script), Some(timeout)) {
                Ok(output) | Err(RunError::TimedOut { output, .. }) => output,
                Err(error) => panic!("unexpected error: {error:?}"),
            };
            slowest = slowest.max(began.elapsed());
            if output.stdout.is_empty() {
                empty += 1;
            } else {
                assert_eq!(output.stdout, b"started\n");
            }
        }
        println!(
            "measure output: {name}: {empty} of {rounds} without output, slowest run {slowest:?}"
        );
    }
}
