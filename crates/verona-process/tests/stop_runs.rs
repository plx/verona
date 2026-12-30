//! Shutting down blocking runs (#946).
//!
//! [`stop_runs`] lasts for the rest of the process, so this file holds one
//! test. Another test beside it could find its own commands refused.
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test builds the std commands that verona_process::run takes, and joins the threads that run them"
)]

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tokio::time::Instant;
use verona_process::{RunError, run, stop_runs};

#[test]
fn stopping_runs_kills_each_running_tree_and_refuses_later_commands() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let survived = dir.path().join("survived");
    // Every process that a command starts holds the write end of this pipe.
    let (mut reader, writer) = std::io::pipe().expect("pipe");
    // One command with a deadline and one without. Each has a background job
    // that would outlive a kill of the shell alone. The third is starting
    // processes when it is stopped (#1430).
    let running = ["with-timeout", "without-timeout", "starting"].map(|name| {
        let ready = dir.path().join(name);
        let mut command = Command::new("/bin/sh");
        let work = match name {
            // Each shell starts the next one, and the last one waits.
            "starting" => {
                "start() { [ $1 -lt 500 ] || exec sleep 60; (start $(($1 + 1))); }; start 0"
            }
            _ => "sleep 60",
        };
        let script =
            format!(r#"(sleep 2; touch "$SURVIVED") & echo started; touch "$READY"; {work}"#);
        command
            .args(["-c", &script])
            .env("READY", &ready)
            .env("SURVIVED", &survived)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(writer.try_clone().expect("clone the pipe"));
        let timeout = (name == "with-timeout").then_some(Duration::from_secs(60));
        (ready, thread::spawn(move || run(command, timeout)))
    });
    drop(writer);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !running.iter().all(|(ready, _)| ready.exists()) {
        assert!(Instant::now() < deadline, "the commands should start");
        thread::sleep(Duration::from_millis(5));
    }

    let stopped = Instant::now();
    stop_runs();
    for (_, run) in running {
        let output = run.join().expect("join").expect("run");
        assert_eq!(output.status.signal(), Some(9), "{:?}", output.status);
        assert_eq!(output.stdout, b"started\n");
    }
    assert!(stopped.elapsed() < Duration::from_secs(5));

    let (gone, all_gone) = mpsc::channel();
    thread::spawn(move || gone.send(std::io::copy(&mut reader, &mut std::io::sink())));
    all_gone
        .recv_timeout(Duration::from_secs(10))
        .expect("a process outlived the stop")
        .expect("read");

    // A caller that tries several commands in turn does not start the next.
    let touched = dir.path().join("touched");
    let mut later = Command::new("touch");
    later.arg(&touched);
    let error = run(later, None).expect_err("refused");
    let RunError::Spawn(source) = &error else {
        panic!("unexpected error: {error:?}");
    };
    assert_eq!(source.to_string(), "Verona is stopping");
    assert!(!touched.exists(), "a command started after the stop");
    // Stopping again changes nothing.
    stop_runs();

    thread::sleep(Duration::from_millis(2500).saturating_sub(stopped.elapsed()));
    assert!(!survived.exists(), "a background job outlived the stop");
}
