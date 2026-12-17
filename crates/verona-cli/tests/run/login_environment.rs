//! Isolated login shells and tool managers through the real CLI (#176).

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, SessionId, method, response, response_with,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::process::Command;
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_exec::login::LoginSnapshot;
use verona_model::{event::SnapshotRecorded, id::Seq};
use verona_store::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    objects::{Digest, ObjectStore},
};

fn executable(path: &Path, source: &str) {
    fs::create_dir_all(path.parent().expect("script parent")).expect("script directory");
    fs::write(path, format!("#!/bin/sh\nset -eu\n{source}\n")).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("make executable");
}

fn fixture(profile: &str, config: &str) -> Fixture {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("user")).expect("fixture home");
    fs::create_dir_all(f.root.join("home/config")).expect("host config directory");
    fs::write(f.root.join("home/config/config.toml"), config).expect("host settings");
    fs::write(f.root.join("user/profile"), profile).expect("isolated profile");
    executable(
        &f.root.join("user/bash"),
        r#"
if [ "$1" = -lc ]; then
    echo probe >> starts
    test -z "${ANTHROPIC_API_KEY-}${HOST_TOKEN-}"
    . "$HOME/profile"
    shift
    exec /bin/sh -c "$@"
fi
exec /bin/sh "$@"
"#,
    );
    f
}

fn command(f: &Fixture, url: &str, name: &str) -> Command {
    let mut cmd = f.subcommand(url, name);
    cmd.env_clear()
        .env("HOME", f.root.join("user"))
        .env("SHELL", f.root.join("user/bash"))
        .env("VERONA_HOME", f.root.join("home"))
        .env("PATH", "/usr/bin:/bin")
        .env("HOST_TOKEN", "host-synthetic-token")
        .env("ANTHROPIC_API_KEY", "fixture-only-key")
        .env("ANTHROPIC_BASE_URL", url);
    cmd
}

async fn execute(cmd: &mut Command) -> Vec<u8> {
    let output = cmd.output().await.expect("launch CLI");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("profile-noise"));
    output.stdout
}

async fn run(f: &Fixture, url: &str) -> SessionId {
    let bytes = execute(command(f, url, "run").args(["--output-format", "json", "Try it."])).await;
    let value: Value = serde_json::from_slice(&bytes).expect("headless JSON");
    value["session"]
        .as_str()
        .expect("session field")
        .parse()
        .expect("session ID")
}

async fn resume(f: &Fixture, url: &str, id: SessionId) {
    execute(command(f, url, "sessions").args([
        "resume",
        &id.to_string(),
        "--prompt",
        "Again.",
        "--json",
    ]))
    .await;
}

fn store(f: &Fixture) -> ProjectStore {
    let layout = StorageLayout::under_home(f.root.join("home"));
    let paths = layout
        .project_data(&ProjectIdentity::resolve(&f.root).expect("fixture identity"))
        .expect("project data");
    ProjectStore::open(paths.dir(), Arc::new(ModelIndexer)).expect("project data")
}

fn snapshots(f: &Fixture, id: SessionId) -> Vec<LoginSnapshot> {
    let store = store(f);
    store
        .read_events(&id, Seq::ZERO)
        .expect("journal entries")
        .into_iter()
        .filter(|event| event.kind.as_str() == "snapshot.recorded")
        .map(|event| {
            serde_json::from_value::<SnapshotRecorded>(event.data).expect("snapshot event")
        })
        .filter(|record| record.source == "shell:login")
        .map(|record| {
            let object = store
                .objects()
                .get(&Digest::from_bytes(*record.snapshot_ref.digest()))
                .expect("snapshot object");
            serde_json::from_slice(&object.bytes).expect("redacted snapshot")
        })
        .collect()
}

async fn model() -> MockServer {
    let model = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST")).respond_with(move |_: &wiremock::Request| {
        let turn = step.fetch_add(1, Ordering::SeqCst);
        let events = if turn.is_multiple_of(2) {
            let args = json!({"command": "managed-tool || echo missing", "description":"Check versions"});
            response_with(&json!({"type":"tool_use","name":"shell","id":format!("call-{turn}"),"input":{}}),
                &json!({"type":"input_json_delta","partial_json":args.to_string()}), "tool_use")
        } else {
            response()
        };
        ResponseTemplate::new(200).set_body_raw(events, "text/event-stream")
    }).mount(&model).await;
    model
}

async fn last_result(model: &MockServer) -> String {
    let calls = model.received_requests().await.expect("recorded requests");
    let sent: Value = calls
        .last()
        .expect("provider call")
        .body_json()
        .expect("sent provider request");
    sent["messages"]
        .as_array()
        .expect("messages array")
        .last()
        .expect("last message")["content"]
        .to_string()
}

const ALLOW: &str = "[[permissions.rules]]\neffect='allow'\ntool={name='shell'}\n";
const ENABLED: &str = "[login_environment]\nenabled=true\n";

#[tokio::test]
async fn toolchain_survives_restart_without_recording_values_or_reexecuting_login() {
    let model = model().await;
    let url = &model.uri();
    let f = fixture(
        r#"
echo profile-noise
echo profile-noise >&2
export PROFILE_SECRET=private-login-token
export PATH="$HOME/manager tools:$PATH"
"#,
        &format!("{ALLOW}{ENABLED}mise=true\ndirenv=true\n"),
    );
    executable(
        &f.root.join("user/manager tools/mise"),
        r#"
test "$1 $2" = "exec --"
test "$MISE_AUTO_INSTALL $MISE_OFFLINE" = "false true"
export PATH="$HOME/fixture toolchain=private-v1:$PATH"
shift 2
exec "$@"
"#,
    );
    executable(
        &f.root.join("user/manager tools/direnv"),
        r#"
test "$1 $2" = "exec ."
export VIRTUAL_ENV="$HOME/private-virtual-env"
shift 2
exec "$@"
"#,
    );
    executable(
        &f.root
            .join("user/fixture toolchain=private-v1/managed-tool"),
        r#"
test "$VIRTUAL_ENV" = "$HOME/private-virtual-env"
test -z "${PROFILE_SECRET-}${ANTHROPIC_API_KEY-}"
echo managed-version
"#,
    );
    execute(command(&f, url, "trust").arg("--yes")).await;
    let id = run(&f, url).await;
    let result = last_result(&model).await;
    assert!(result.contains("managed-version"), "{result}");
    let first = snapshots(&f, id);
    assert!(
        matches!(first.as_slice(), [LoginSnapshot::Started, LoginSnapshot::Captured{names, ..}] if names.contains(&"PATH".to_owned()) && names.contains(&"VIRTUAL_ENV".to_owned())),
        "{first:?}"
    );
    fs::write(f.root.join("user/profile"), "exit 1").expect("replace profile");
    resume(&f, url, id).await;
    assert!(last_result(&model).await.contains("managed-version"));
    assert_eq!(snapshots(&f, id), first);
    let mut bundle = Vec::new();
    store(&f)
        .export_session(id, &mut bundle)
        .expect("export session");
    for value in [
        "profile-noise",
        "private-login-token",
        "private-v1",
        "private-virtual-env",
        "host-synthetic-token",
    ] {
        assert!(
            !bundle
                .windows(value.len())
                .any(|window| window == value.as_bytes())
        );
    }
    for value in [
        "profile-noise",
        "private-login-token",
        "host-synthetic-token",
    ] {
        super::secret_output::assert_storage_scrubbed(&f.root.join("home/data"), value.as_bytes());
    }
    execute(command(&f, url, "trust").arg("--revoke")).await;
    resume(&f, url, id).await;
    assert!(last_result(&model).await.contains("missing"));
    assert_eq!(snapshots(&f, id).last(), Some(&LoginSnapshot::Disabled));
    assert_eq!(
        fs::read_to_string(f.root.join("starts")).expect("probe log"),
        "probe\n"
    );
}

#[tokio::test]
async fn a_new_session_observes_a_changed_profile_but_missing_private_data_never_reprobes() {
    let model = model().await;
    let url = &model.uri();
    let f = fixture(
        "export PATH=\"$HOME/v1:$PATH\" JAVA_HOME=private-alias",
        &format!(
            "{ALLOW}{ENABLED}[credentials.anthropic]\nenv=['ANTHROPIC_API_KEY','JAVA_HOME']\n"
        ),
    );
    for version in ["v1", "v2"] {
        executable(
            &f.root.join("user").join(version).join("managed-tool"),
            &format!("test -z \"${{JAVA_HOME-}}\"\necho {version}"),
        );
    }
    execute(command(&f, url, "trust").arg("--yes")).await;
    let first = run(&f, url).await;
    assert!(last_result(&model).await.contains("v1"));
    fs::write(
        f.root.join("user/profile"),
        "export PATH=\"$HOME/v2:$PATH\"",
    )
    .expect("profile v2");
    let second = run(&f, url).await;
    assert!(last_result(&model).await.contains("v2"));
    assert_ne!(first, second);
    super::secret_output::assert_storage_scrubbed(&f.root.join("home/data"), b"private-alias");
    let layout = StorageLayout::under_home(f.root.join("home"));
    let paths = layout
        .project_data(&ProjectIdentity::resolve(&f.root).expect("fixture identity"))
        .expect("project data");
    let LoginSnapshot::Captured { digest, .. } = &snapshots(&f, first)[1] else {
        panic!("expected a captured login");
    };
    fs::remove_file(paths.dir().join("login").join(digest)).expect("simulate unavailable copy");
    resume(&f, url, first).await;
    assert!(last_result(&model).await.contains("missing"));
    assert_eq!(
        snapshots(&f, first).last(),
        Some(&LoginSnapshot::Unavailable)
    );
    assert_eq!(
        fs::read_to_string(f.root.join("starts")).expect("probe log"),
        "probe\nprobe\n"
    );
}

#[tokio::test]
async fn neither_an_untrusted_checkout_nor_repository_settings_can_launch_a_profile() {
    let model = model().await;
    let url = &model.uri();
    let f = fixture("exit 1", &format!("{ALLOW}{ENABLED}"));
    let untrusted = run(&f, url).await;
    assert_eq!(snapshots(&f, untrusted), []);
    execute(command(&f, url, "trust").arg("--yes")).await;
    fs::write(f.root.join("home/config/config.toml"), ALLOW).expect("restrict host settings");
    fs::create_dir_all(f.root.join(".verona")).expect("checkout settings directory");
    fs::write(f.root.join(".verona/config.toml"), ENABLED).expect("checkout settings");
    let trusted = run(&f, url).await;
    assert_eq!(snapshots(&f, trusted), []);
    assert!(!f.root.join("starts").exists());
}

#[tokio::test]
async fn broken_and_slow_startup_fall_back_once_per_session() {
    for (profile, timeout, expected) in [
        ("exec sleep 20", 300, LoginSnapshot::TimedOut),
        ("echo truncated; exit 0", 3000, LoginSnapshot::Failed),
        (
            "dd if=/dev/zero bs=1024 count=129",
            3000,
            LoginSnapshot::Failed,
        ),
        ("exit 8", 3000, LoginSnapshot::Failed),
    ] {
        let model = model().await;
        let url = &model.uri();
        let f = fixture(profile, &format!("{ALLOW}{ENABLED}timeout_ms={timeout}\n"));
        execute(command(&f, url, "trust").arg("--yes")).await;
        let id = run(&f, url).await;
        assert_eq!(snapshots(&f, id), [LoginSnapshot::Started, expected]);
        assert!(last_result(&model).await.contains("missing"));
        resume(&f, url, id).await;
        assert_eq!(
            fs::read_to_string(f.root.join("starts")).expect("one probe"),
            "probe\n"
        );
    }
}
