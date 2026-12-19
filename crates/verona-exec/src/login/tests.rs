//! Login capture framing and private snapshot storage (#176).

use super::*;
use proptest::prelude::*;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use verona_model::id::{IdGen, SequentialIdGen};

fn frame(path: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for &name in PATHS {
        bytes.extend(name.as_bytes());
        if name == "PATH" {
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
        assert!(other.read(digest).await.is_none());
    }
    let file = path.join(digest.as_digest().to_hex());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("widen");
    assert!(store().read(digest).await.is_none());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("restrict");
    fs::write(&file, frame(b"changed")).expect("corrupt");
    assert!(store().read(digest).await.is_none());
    let other = path.join("other");
    fs::rename(&file, &other).expect("move");
    fs::write(&other, bytes).expect("original bytes");
    symlink(&other, &file).expect("link");
    assert!(store().read(digest).await.is_none());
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
    let (snapshot, _) = bind_capture(store().write(payload.clone()).await, &secrets);
    let key = "77e585f7491be7be1792195793df824aca105fe1f1184586b6e1c3282bc61e4e";
    assert_eq!(fs::read(path.join(key)).expect("old file name"), payload);
    let recorded = format!(r#"{{"status":"captured","digest":"{key}","names":["PATH"]}}"#);
    assert_eq!(serde_json::to_string(&snapshot).unwrap(), recorded);
    let replay: LoginSnapshot = serde_json::from_str(&recorded).expect("old snapshot");
    assert_eq!(replay, snapshot);
    let LoginSnapshot::Captured { digest, .. } = replay else {
        panic!("expected a capture");
    };
    assert_eq!(
        bind_capture(store().read(digest).await, &secrets).0,
        snapshot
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

#[tokio::test]
async fn incomplete_probe_is_never_launched_again() {
    let temp = tempfile::tempdir().expect("private temporary directory");
    let local = LocalEnvironment::new(temp.path())
        .expect("local")
        .with_shell(crate::process::Shell::new("/does-not-exist", ["-c"]))
        .with_login_environment(
            LoginSettings {
                enabled: true,
                ..LoginSettings::default()
            },
            true,
            temp.path(),
        );
    let session = SequentialIdGen::new().next_id();
    let binding = local
        .session_login(session, Some(LoginSnapshot::Started))
        .await
        .expect("bound");
    assert_eq!(binding.snapshot, LoginSnapshot::Failed);
    assert!(!binding.environment.probes_login());
    assert!(
        binding
            .environment
            .session_login(session, None)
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
