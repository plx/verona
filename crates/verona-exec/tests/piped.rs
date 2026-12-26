//! Bounded protocol pipes and tree ownership for packaged execution (#1591).

#![cfg(test)]
#![cfg(unix)]

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use verona_exec::process::{PipeError, PipeLimits, PipeOutput, run_piped};
use verona_types::ByteSize;

const HELPER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/packaged.sh");

fn limits() -> PipeLimits {
    PipeLimits {
        stdout: ByteSize::from_mib(1),
        stderr: ByteSize::from_kib(256),
        timeout: Duration::from_secs(10),
    }
}

async fn run(
    directory: &Path,
    action: &str,
    fixed: &str,
    input: &[u8],
    limits: PipeLimits,
    cancel: &CancellationToken,
) -> Result<PipeOutput, PipeError> {
    let args = [
        OsString::from(HELPER),
        OsString::from(action),
        OsString::from(fixed),
    ];
    run_piped(
        Path::new("/bin/sh"),
        &args,
        directory,
        input,
        limits,
        cancel.cancelled(),
    )
    .await
}

#[tokio::test]
async fn literal_arguments_cleared_environment_working_directory_and_separate_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let argument = "$(touch forbidden); 'a b'\nnext";
    let input = "private request\n$(touch forbidden)";
    let out = run(
        &path,
        "literal",
        argument,
        input.as_bytes(),
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(out.exit.success());
    assert_eq!(
        out.stdout,
        format!("{}\n{argument}\n{input}", path.display()).as_bytes()
    );
    assert_eq!(out.stderr, b"private diagnostics");
    assert!(!format!("{out:?}").contains("private"));
    assert!(!path.join("forbidden").exists());
}

#[tokio::test]
async fn concurrent_writes_and_reads_do_not_wait_for_pipe_capacity() {
    let temp = tempfile::tempdir().unwrap();
    let input = vec![42; 256 * 1024];
    let out = run(
        temp.path(),
        "simultaneous",
        "",
        &input,
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(out.exit.success());
    assert_eq!(out.stdout.len(), 128 * 1024 + input.len());
    assert_eq!(out.stderr.len(), 128 * 1024);
    assert_eq!(&out.stdout[128 * 1024..], input);
}

#[tokio::test]
async fn either_overflow_stops_the_process_and_discards_both_streams() {
    let temp = tempfile::tempdir().unwrap();
    for action in ["overflow", "diagnostic-overflow"] {
        let limits = PipeLimits {
            stdout: ByteSize::new(100),
            stderr: ByteSize::new(200),
            ..limits()
        };
        let error = run(
            temp.path(),
            action,
            "",
            b"",
            limits,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(error.started());
        assert!(matches!(error, PipeError::Overflow));
    }
}

#[tokio::test]
async fn timeout_and_cancel_distinguish_before_launch_from_an_interrupted_write() {
    let temp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = run(temp.path(), "marker", "refused", b"", limits(), &cancel)
        .await
        .unwrap_err();
    assert!(!error.started());
    assert!(matches!(error, PipeError::CancelledBeforeLaunch));
    assert!(!temp.path().join("refused").exists());

    let cancel = CancellationToken::new();
    let short = PipeLimits {
        timeout: Duration::from_millis(100),
        ..limits()
    };
    let error = run(temp.path(), "idle", "", b"", short, &cancel)
        .await
        .unwrap_err();
    assert!(error.started());
    assert!(matches!(error, PipeError::Timeout));

    let marker = temp.path().join("marker");
    let running = run(temp.path(), "marker", "marker", b"", limits(), &cancel);
    let trigger = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match std::fs::read(&marker) {
                    Ok(bytes) if bytes == b"started\n" => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => panic!("cannot inspect marker: {error}"),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(running, trigger);
    let error = result.unwrap_err();
    assert!(error.started());
    assert!(matches!(error, PipeError::Cancelled));
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "started\n");
}

#[tokio::test]
async fn a_descendant_holding_the_pipe_dies_on_early_leader_exit() {
    let temp = tempfile::tempdir().unwrap();
    let result = run(
        temp.path(),
        "background",
        "orphan",
        b"",
        limits(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(result.exit.success());
    assert_eq!(result.stdout, b"leader exited");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!temp.path().join("orphan").exists());
}
