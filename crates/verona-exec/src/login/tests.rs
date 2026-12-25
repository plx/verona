//! Login capture framing and private snapshot storage (#176), and what a
//! failure says (#1360).

use super::*;
use proptest::prelude::*;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{fs, io};
use verona_credentials::resolve::{CredentialsConfig, ProviderCredentials};
use verona_model::id::{IdGen, SequentialIdGen};
use verona_types::error::ErrorChain;

use crate::{env::EnvError, process::ProcessError};

fn frame(path: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for name in PATHS {
        bytes.extend(name.as_str().as_bytes());
        if name.as_str() == "PATH" {
            bytes.extend(b"\0x\0");
            bytes.extend(path);
            bytes.push(0);
        } else {
            bytes.extend(b"\0\0\0");
        }
    }
    bytes.extend(b"end\0");
    bytes
}

proptest! {
    #[test]
    fn framed_path_is_byte_exact_and_rejects_a_missing_tail(
        path in prop::collection::vec(1u8..=255, 1..1024),
        cut in any::<usize>(),
    ) {
        let bytes = frame(&path);
        let secrets = SecretEnvironment::default();
        let variables = decode(&bytes, &secrets).expect("valid capture");
        prop_assert_eq!(variables[0].1.as_ref().expect("path").as_encoded_bytes(), path);
        prop_assert!(decode(&bytes[..cut % bytes.len()], &secrets).is_none());
    }
}

#[test]
fn login_overlays_come_before_explicit_overrides_and_never_escape_debug() {
    let login = Login::Bound(vec![("PATH".into(), Some("private-path".into()))]);
    let mut spec = CommandSpec::shell("true")
        .env("PATH", "override")
        .env_remove("PATH");
    login.apply(&mut spec);
    assert_eq!(spec.env.len(), 3);
    assert_eq!(spec.env[1].1, Some("override".into()));
    assert!(spec.env[2].1.is_none());
    let mut cleared = CommandSpec::shell("true").env_clear();
    login.apply(&mut cleared);
    assert_eq!(cleared.env, Variables::new());
    assert!(!format!("{login:?}").contains("private-path"));
}

#[tokio::test]
async fn private_path_is_bound_to_the_session_checkout_and_digest() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    let path = temp.path().join("login");
    let ids = SequentialIdGen::new();
    let (one, two): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
    // These distinct directory names would look identical after lossy decoding.
    let root = Path::new(OsStr::from_bytes(b"/project-\xfe"));
    let other_root = Path::new(OsStr::from_bytes(b"/project-\xff"));
    let store = || private::Store::new(&path, one, root);
    let (digest, bytes) = store().write(frame(b"versions")).await.expect("persist");
    assert_eq!(store().read(digest).await.expect("read").1, bytes);
    for other in [
        private::Store::new(&path, two, root),
        private::Store::new(&path, one, other_root),
    ] {
        assert_refused(other, digest, LoginCause::DigestMismatch).await;
    }
    let file = path.join(digest.as_digest().to_hex());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("widen");
    assert_refused(store(), digest, LoginCause::UnsafeFile).await;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("restrict");
    fs::write(&file, frame(b"changed")).expect("corrupt");
    assert_refused(store(), digest, LoginCause::DigestMismatch).await;
    fs::write(&file, vec![b'x'; LIMIT + 1]).expect("grow");
    assert_refused(store(), digest, LoginCause::DigestMismatch).await;
    let other = path.join("other");
    fs::rename(&file, &other).expect("move");
    // A missing file is the only one that counts as missing.
    let error = assert_refused(store(), digest, LoginCause::MissingFile).await;
    assert_eq!(system_kind(&error), Some(io::ErrorKind::NotFound));
    fs::write(&other, bytes).expect("original bytes");
    symlink(&other, &file).expect("link");
    let error = assert_refused(store(), digest, LoginCause::UnsafeFile).await;
    assert!(error.io_error().is_some(), "{error:?}");
    fs::remove_file(&file).expect("unlink");
    fs::hard_link(&other, &file).expect("second name");
    assert_refused(store(), digest, LoginCause::UnsafeFile).await;
    fs::remove_file(&file).expect("remove the second name");
    fs::create_dir(&file).expect("directory in place of the file");
    assert_refused(store(), digest, LoginCause::UnsafeFile).await;
}

/// The error of a capture that cannot be read back, which says why.
async fn assert_refused(
    store: private::Store,
    digest: LoginCaptureDigest,
    cause: LoginCause,
) -> LoginError {
    let error = store.read(digest).await.expect_err("refused capture");
    assert_eq!(error.kind(), Some(cause), "{error:?}");
    assert_eq!(
        error.snapshot(),
        LoginSnapshot::Unavailable { cause: Some(cause) }
    );
    error
}

fn system_kind(error: &LoginError) -> Option<io::ErrorKind> {
    error.io_error().map(io::Error::kind)
}

#[tokio::test]
async fn the_private_directory_must_be_a_directory_of_this_account_alone() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    let session = SequentialIdGen::new().next_id();
    let at = |name: &str| {
        let path = temp.path().join(name);
        private::Store::new(&path, session, Path::new("/project"))
    };
    let payload = || frame(b"versions");
    let (digest, _) = at("login").write(payload()).await.expect("persist");
    fs::set_permissions(temp.path().join("login"), fs::Permissions::from_mode(0o755))
        .expect("widen");
    symlink(temp.path().join("login"), temp.path().join("link")).expect("link");
    for name in ["login", "link"] {
        assert_refused(at(name), digest, LoginCause::UnsafeFile).await;
        let error = at(name).write(payload()).await.expect_err("unsafe place");
        assert!(matches!(error, LoginError::UnsafeDirectory(_)), "{error:?}");
    }
    assert_refused(at("absent"), digest, LoginCause::MissingFile).await;

    // A file where the directory belongs.
    fs::write(temp.path().join("file"), "").expect("file");
    assert_refused(at("file"), digest, LoginCause::UnsafeFile).await;
    let error = at("file").write(payload()).await.expect_err("no directory");
    assert_eq!(
        error.to_string(),
        "could not create the private login directory"
    );
    assert_eq!(system_kind(&error), Some(io::ErrorKind::AlreadyExists));
    assert_eq!(
        error.snapshot(),
        LoginSnapshot::Unavailable {
            cause: Some(LoginCause::Io)
        }
    );
}

#[tokio::test]
async fn a_capture_is_never_written_over_an_existing_file() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    let path = temp.path().join("login");
    let session = SequentialIdGen::new().next_id();
    let write = || {
        let store = private::Store::new(&path, session, Path::new("/project"));
        store.write(frame(b"versions"))
    };
    write().await.expect("persist");
    let error = write().await.expect_err("second write");
    assert_eq!(error.kind(), Some(LoginCause::Io));
    assert_eq!(system_kind(&error), Some(io::ErrorKind::AlreadyExists));
}

// Journaled snapshots name a capture by this digest. A change to the bytes
// the identity hashes would orphan every recorded capture.
#[tokio::test]
async fn capture_digest_for_a_fixed_session_and_checkout_is_stable() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    let session: SessionId = "ses_0193b3c4d5e67f708192a3b4c5d6e7f8"
        .parse()
        .expect("session id");
    let path = temp.path().join("login");
    let store = || private::Store::new(&path, session, Path::new("/project"));
    let payload = frame(b"versions");
    let secrets = SecretEnvironment::default();
    let (digest, bytes) = store().write(payload.clone()).await.expect("persist");
    let (snapshot, _) = bind_capture(digest, &bytes, &secrets).expect("bound");
    let key = "77e585f7491be7be1792195793df824aca105fe1f1184586b6e1c3282bc61e4e";
    assert_eq!(fs::read(path.join(key)).expect("old file name"), payload);
    let recorded = format!(r#"{{"status":"captured","digest":"{key}","names":["PATH"]}}"#);
    assert_eq!(serde_json::to_string(&snapshot).unwrap(), recorded);
    let replay: LoginSnapshot = serde_json::from_str(&recorded).expect("old snapshot");
    assert_eq!(replay, snapshot);
    let LoginSnapshot::Captured { digest, .. } = replay else {
        panic!("expected a capture");
    };
    let (digest, bytes) = store().read(digest).await.expect("read back");
    assert_eq!(
        bind_capture(digest, &bytes, &secrets).expect("bound").0,
        snapshot
    );

    // The bytes are the recorded ones, but one of the names is a secret now.
    let config = CredentialsConfig {
        providers: [(
            "custom".into(),
            ProviderCredentials {
                env: Some(vec![EnvVarName::from_static("JAVA_HOME")]),
                ..Default::default()
            },
        )]
        .into(),
    };
    let secrets = SecretEnvironment::from_config(&config);
    let error = bind_capture(digest, &bytes, &secrets).expect_err("other variables");
    assert_eq!(
        error.snapshot(),
        LoginSnapshot::Unavailable {
            cause: Some(LoginCause::OtherVariables)
        }
    );
}

#[test]
fn captured_snapshot_rejects_a_malformed_digest_at_deserialization() {
    for digest in [
        "../elsewhere".to_owned(),
        "f".repeat(63),
        "F".repeat(64),
        "g".repeat(64),
        format!("blake3:{}", "f".repeat(64)),
    ] {
        let snapshot = serde_json::json!({"status":"captured","digest":digest,"names":["PATH"]});
        assert!(
            serde_json::from_value::<LoginSnapshot>(snapshot).is_err(),
            "{digest}"
        );
    }
}

/// `LoginSnapshot` as it was before #1360.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum EarlierSnapshot {
    Started,
    Captured {
        digest: LoginCaptureDigest,
        names: Vec<String>,
    },
    TimedOut,
    Failed,
    Unavailable,
    Disabled,
}

#[test]
fn a_snapshot_from_before_the_causes_keeps_its_bytes_and_meaning() {
    let digest = LoginCaptureDigest::from(Blake3Digest::of(b"capture"));
    for (earlier, now) in [
        (EarlierSnapshot::Started, LoginSnapshot::Started),
        (
            EarlierSnapshot::Captured {
                digest,
                names: vec!["PATH".to_owned()],
            },
            LoginSnapshot::Captured {
                digest,
                names: vec![EnvVarName::from_static("PATH")],
            },
        ),
        (EarlierSnapshot::TimedOut, LoginSnapshot::TimedOut),
        (
            EarlierSnapshot::Failed,
            LoginSnapshot::Failed { cause: None },
        ),
        (
            EarlierSnapshot::Unavailable,
            LoginSnapshot::Unavailable { cause: None },
        ),
        (EarlierSnapshot::Disabled, LoginSnapshot::Disabled),
    ] {
        let recorded = serde_json::to_string(&earlier).expect("earlier form");
        let read: LoginSnapshot = serde_json::from_str(&recorded).expect("earlier snapshot");
        assert_eq!(read, now);
        assert_eq!(serde_json::to_string(&read).expect("same form"), recorded);
    }
}

/// Every cause with its stored form. The match makes a new one fail to compile
/// until it is in the list.
fn causes() -> Vec<(LoginCause, &'static str)> {
    use LoginCause::{
        DigestMismatch, ExitStatus, Interrupted, InvalidOutput, Io, MissingFile, NotStarted,
        OtherVariables, OutputTooLarge, Unknown, UnsafeFile,
    };
    let next = |cause| {
        Some(match cause {
            NotStarted => ExitStatus,
            ExitStatus => OutputTooLarge,
            OutputTooLarge => InvalidOutput,
            InvalidOutput => Interrupted,
            Interrupted => MissingFile,
            MissingFile => UnsafeFile,
            UnsafeFile => Io,
            Io => DigestMismatch,
            DigestMismatch => OtherVariables,
            OtherVariables => Unknown,
            Unknown => return None,
        })
    };
    std::iter::successors(Some(NotStarted), |cause| next(*cause))
        .zip([
            "not_started",
            "exit_status",
            "output_too_large",
            "invalid_output",
            "interrupted",
            "missing_file",
            "unsafe_file",
            "io",
            "digest_mismatch",
            "other_variables",
            "unknown",
        ])
        .collect()
}

#[test]
fn an_earlier_version_reads_a_snapshot_with_any_cause() {
    let causes = causes();
    assert_eq!(causes.last().expect("a cause").0, LoginCause::Unknown);
    for (cause, stored) in causes {
        let cause = Some(cause);
        for (snapshot, status, earlier) in [
            (
                LoginSnapshot::Failed { cause },
                "failed",
                EarlierSnapshot::Failed,
            ),
            (
                LoginSnapshot::Unavailable { cause },
                "unavailable",
                EarlierSnapshot::Unavailable,
            ),
        ] {
            let recorded = serde_json::to_string(&snapshot).expect("snapshot");
            assert_eq!(
                recorded,
                format!(r#"{{"status":"{status}","cause":"{stored}"}}"#)
            );
            assert_eq!(
                serde_json::from_str::<LoginSnapshot>(&recorded).expect("same version"),
                snapshot
            );
            assert_eq!(
                serde_json::from_str::<EarlierSnapshot>(&recorded).expect("earlier version"),
                earlier
            );
        }
    }
}

#[test]
fn a_cause_from_a_later_version_still_reads() {
    let recorded = r#"{"status":"failed","cause":"from_a_later_version"}"#;
    assert_eq!(
        serde_json::from_str::<LoginSnapshot>(recorded).expect("later snapshot"),
        LoginSnapshot::Failed {
            cause: Some(LoginCause::Unknown)
        }
    );
}

/// Part of the shell's path, its output and its environment below.
const PRIVATE: &str = "synthetic-private";

/// Binds a new session with this script as the login shell.
async fn probe_with(directory: &Path, script: Option<&str>, timeout_ms: u64) -> LoginBinding {
    let shell = directory.join(format!("{PRIVATE}-shell"));
    if let Some(script) = script {
        let source = format!("#!/bin/sh\n{script}\n");
        verona_testkit::executable::write_executable(&shell, &source).expect("login shell");
    }
    let settings = LoginSettings {
        enabled: true,
        timeout_ms: Millis::new(timeout_ms).expect("in range"),
        ..LoginSettings::default()
    };
    LocalEnvironment::new(directory)
        .expect("local")
        .with_shell(crate::process::Shell::new(shell, ["-c"]))
        .with_login_environment(settings, true, directory)
        .session_login(SequentialIdGen::new().next_id(), None)
        .await
        .expect("bound")
}

#[tokio::test]
async fn a_failed_probe_says_why_without_the_shells_path_or_output() {
    let noise = format!("echo {PRIVATE}; echo {PRIVATE} >&2");
    let capture = r#"shift; exec /bin/sh -c "$@""#;
    for (script, cause, message) in [
        (
            None,
            LoginCause::NotStarted,
            "the login shell could not be run",
        ),
        (
            Some(format!("{noise}; exit 8")),
            LoginCause::ExitStatus,
            "the login shell exited with status 8",
        ),
        (
            Some(format!("{noise}; kill -9 $$")),
            LoginCause::ExitStatus,
            "the login shell was ended by signal 9",
        ),
        (
            Some("dd if=/dev/zero bs=1024 count=129".to_owned()),
            LoginCause::OutputTooLarge,
            "the login shell wrote more than 128 KiB to standard output",
        ),
        (
            Some(format!("{noise}; exit 0")),
            LoginCause::InvalidOutput,
            "the login shell ended without printing its toolchain paths",
        ),
        (
            // A capture needs a `PATH`.
            Some(format!("{noise}; PATH=; {capture}")),
            LoginCause::InvalidOutput,
            "the login shell ended without printing its toolchain paths",
        ),
    ] {
        let temp = tempfile::tempdir().expect("private temporary directory");
        let binding = probe_with(temp.path(), script.as_deref(), 20_000).await;
        let error = binding.failure.expect("failure");
        assert_eq!(error.to_string(), message);
        assert_eq!(
            binding.snapshot,
            LoginSnapshot::Failed { cause: Some(cause) }
        );
        assert_eq!(
            system_kind(&error),
            script.is_none().then_some(io::ErrorKind::NotFound)
        );
        // Only the whole chain names the shell, for the host.
        let chain = ErrorChain::new(&error).to_string();
        assert_eq!(chain.contains(PRIVATE), script.is_none(), "{chain}");
    }

    let temp = tempfile::tempdir().expect("private temporary directory");
    let binding = probe_with(temp.path(), Some("exec sleep 20"), 50).await;
    let error = binding.failure.expect("timeout");
    assert_eq!(
        error.to_string(),
        "the login shell did not finish within 50 ms"
    );
    assert_eq!(error.kind(), None);
    assert_eq!(binding.snapshot, LoginSnapshot::TimedOut);

    let temp = tempfile::tempdir().expect("private temporary directory");
    let binding = probe_with(temp.path(), Some(&format!("{noise}; {capture}")), 20_000).await;
    assert!(binding.failure.is_none(), "{:?}", binding.failure);
    assert!(matches!(binding.snapshot, LoginSnapshot::Captured { .. }));
}

#[test]
fn a_process_that_started_is_not_reported_as_not_started() {
    let kind = io::ErrorKind::Interrupted;
    let wait = LoginError::Run(EnvError::Process(ProcessError::Wait(kind.into())));
    assert_eq!(wait.kind(), Some(LoginCause::Io));
    assert_eq!(system_kind(&wait), Some(kind));
    let outside = EnvError::OutsideRoots {
        path: "/elsewhere".into(),
    };
    let outside = LoginError::Run(outside);
    assert_eq!(outside.kind(), Some(LoginCause::NotStarted));
    assert!(outside.io_error().is_none());
}

#[tokio::test]
async fn a_recorded_failure_is_kept_and_not_reported_again() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    for snapshot in [
        LoginSnapshot::Failed { cause: None },
        LoginSnapshot::Failed {
            cause: Some(LoginCause::ExitStatus),
        },
        LoginSnapshot::Unavailable {
            cause: Some(LoginCause::Unknown),
        },
        LoginSnapshot::TimedOut,
        LoginSnapshot::Disabled,
    ] {
        let binding = resume_with(temp.path(), snapshot.clone()).await;
        assert_eq!(binding.snapshot, snapshot);
        assert!(binding.failure.is_none(), "{:?}", binding.failure);
    }
}

/// Binds a session that recorded this snapshot, with a shell that cannot run.
async fn resume_with(directory: &Path, previous: LoginSnapshot) -> LoginBinding {
    LocalEnvironment::new(directory)
        .expect("local")
        .with_shell(crate::process::Shell::new("/does-not-exist", ["-c"]))
        .with_login_environment(
            LoginSettings {
                enabled: true,
                ..LoginSettings::default()
            },
            true,
            directory,
        )
        .session_login(SequentialIdGen::new().next_id(), Some(previous))
        .await
        .expect("bound")
}

#[tokio::test]
async fn incomplete_probe_is_never_launched_again() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    let binding = resume_with(temp.path(), LoginSnapshot::Started).await;
    assert_eq!(
        binding.snapshot,
        LoginSnapshot::Failed {
            cause: Some(LoginCause::Interrupted)
        }
    );
    assert!(matches!(binding.failure, Some(LoginError::Interrupted)));
    assert!(!binding.environment.probes_login());
    assert!(
        binding
            .environment
            .session_login(SequentialIdGen::new().next_id(), None)
            .await
            .is_none()
    );
}

#[test]
fn the_timeout_range_is_checked_when_the_settings_are_read() {
    let read = |timeout_ms: u64| {
        serde_json::from_value::<LoginSettings>(serde_json::json!({ "timeout_ms": timeout_ms }))
    };
    assert_eq!(LoginSettings::default().timeout_ms.get(), 3000);
    for timeout_ms in [1, 65_535] {
        assert_eq!(read(timeout_ms).unwrap().timeout_ms.get(), timeout_ms);
    }
    for timeout_ms in [0, 65_536] {
        let error = read(timeout_ms).unwrap_err().to_string();
        assert!(
            error.contains("expected a whole number of milliseconds from 1 to 65535"),
            "{error}"
        );
    }
}
