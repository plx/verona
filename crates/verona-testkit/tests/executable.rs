//! Scripts that a test writes and runs while other threads fork (#1196).

#![cfg(test)]
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the scripts they wrote and fork children that exit on their own"
)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use verona_testkit::executable::write_executable;

/// Linux only. macOS runs a script that is open for writing, so the test would
/// pass there whatever the helper did, and a child that the standard library
/// forks there can abort before it calls `exec` (#676).
#[cfg(target_os = "linux")]
mod while_other_threads_fork {
    use std::{
        process::Command,
        sync::atomic::{AtomicBool, Ordering},
        thread,
    };

    use verona_testkit::executable::write_executable;

    /// Start a child that keeps copies of this process's descriptors for up to a
    /// few milliseconds. Setting `PATH` makes the standard library fork, and the
    /// child then searches that `PATH`, where all but the last two directories
    /// are missing, before it calls `exec`.
    fn fork_and_linger() {
        let path = format!("{}/usr/bin:/bin", "/missing:".repeat(500));
        Command::new("true")
            .env("PATH", path)
            .status()
            .expect("start true");
    }

    // This fails if `write_executable` writes the file in this process.
    #[test]
    fn a_written_script_runs() {
        const SCRIPTS: usize = 200;

        let dir = tempfile::tempdir().expect("temporary directory");
        // The shell stops reading at `exit`. The padding makes the write last
        // longer, so that more forks fall into it.
        let source = format!("#!/bin/sh\nexit 0\n{}\n", "#".repeat(100_000));
        let done = AtomicBool::new(false);
        let failures = thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        fork_and_linger();
                    }
                });
            }
            let failures: Vec<_> = (0..SCRIPTS)
                .filter_map(|n| {
                    let script = dir.path().join(format!("script-{n}"));
                    write_executable(&script, &source)
                        .and_then(|()| Command::new(&script).status())
                        .err()
                })
                .collect();
            done.store(true, Ordering::Relaxed);
            failures
        });
        assert!(
            failures.is_empty(),
            "{} of {SCRIPTS} scripts did not run: {}",
            failures.len(),
            failures[0]
        );
    }
}

#[test]
fn the_source_is_written_as_given_and_replaces_the_file() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let script = dir.path().join("a script");
    write_executable(&script, "#!/bin/sh\nexit 1\n# a longer first version\n")
        .expect("first version");
    let source = "#!/bin/sh\nprintf '%s\\n' \"$1\" '100% \\$HOME'\n\n";
    write_executable(&script, source).expect("second version");
    assert_eq!(fs::read_to_string(&script).expect("read back"), source);
    let mode = fs::metadata(&script)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    let output = Command::new(&script).arg("word").output().expect("run");
    assert_eq!(output.stdout, b"word\n100% \\$HOME\n");
}

#[test]
fn a_file_that_cannot_be_written_is_an_error() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let script = dir.path().join("missing/script");
    let error = write_executable(&script, "#!/bin/sh\n").expect_err("no such directory");
    assert!(error.to_string().contains("exit status"), "{error}");
}
