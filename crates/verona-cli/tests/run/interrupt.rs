//! Ctrl-C while a command starts, before any turn runs (#1181).
//!
//! No test depends on how soon Verona starts. Each one first waits for a sign
//! that Ctrl-C already has the effect that the test expects. If Verona may
//! still be short of the wait that the test is about, the test also sleeps for
//! a moment, and it passes if the signal comes too early all the same. The
//! tightest limit on handling the signal is the sandbox probe's own deadline
//! of 5 seconds.

use super::{
    Fixture, Mock, MockServer, ResponseTemplate,
    login_environment::executable,
    method, response,
    serve::{DEADLINE, SlowHelper, group_ends, signal},
};
use serde_json::json;
use std::{
    fs,
    io::Write,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    time::{sleep, timeout},
};
use verona_testkit::checkout::python;

const SIGINT: i32 = 2;
/// A provider that a test never reaches.
const NOWHERE: &str = "http://127.0.0.1:1";

async fn model() -> MockServer {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&model)
        .await;
    model
}

fn configure(fixture: &Fixture, settings: &str) {
    let config = fixture.root.join("home/config");
    fs::create_dir_all(&config).expect("host configuration directory");
    fs::write(config.join("config.toml"), settings).expect("write host settings");
}

/// A Verona command that finds no provider key in its environment.
fn keyless(fixture: &Fixture, args: &[&str]) -> Command {
    let mut command = fixture.subcommand(NOWHERE, args[0]);
    command.args(&args[1..]).env_remove("ANTHROPIC_API_KEY");
    command
}

async fn finish(child: Child) -> Output {
    timeout(DEADLINE, child.wait_with_output())
        .await
        .expect("Ctrl-C ends the command")
        .expect("wait for verona")
}

/// Asserts that Ctrl-C ended the command, which printed neither a result nor
/// an error.
fn assert_interrupted(output: &Output) {
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// Shell source that records the shell's process ID in `path`.
fn record_pid(path: &Path) -> String {
    let path = path.display();
    format!("echo $$ > '{path}.partial' && mv '{path}.partial' '{path}'")
}

/// Waits for the process ID that [`record_pid`] writes. Verona makes that
/// process the leader of a group, so this is the group's ID too.
async fn recorded_group(path: &Path) -> String {
    timeout(DEADLINE, async {
        loop {
            if let Ok(pid) = fs::read_to_string(path) {
                break pid.trim().to_owned();
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Verona starts the process")
}

#[tokio::test]
async fn ctrl_c_kills_the_credential_helper_of_each_command_that_resolves_keys() {
    for args in [
        &["run", "Hello."][..],
        &["sessions", "resume", "--latest", "--prompt", "Hello."],
        &["doctor"],
        &["models", "roles"],
        &["models", "resolve", "main"],
    ] {
        let fixture = Fixture::new();
        if args[0] == "sessions" {
            let recorded = fixture.run(&model().await.uri(), "json").await;
            assert!(recorded.status.success(), "{recorded:?}");
        }
        let helper = SlowHelper::configure(&fixture);
        let child = keyless(&fixture, args).spawn().expect("start verona");
        let group = helper.group().await;
        signal(&child, "-INT");
        assert_interrupted(&finish(child).await);
        group_ends(&group).await;
    }
}

/// Makes the provider's key file a named pipe, so that reading the key blocks
/// until the pipe has a writer and that writer closes it.
fn stuck_key(fixture: &Fixture) -> PathBuf {
    let key = fixture.root.join("key");
    let made = std::process::Command::new("mkfifo")
        .arg(&key)
        .status()
        .expect("run mkfifo");
    assert!(made.success());
    configure(
        fixture,
        &format!("[credentials.anthropic]\nfile='{}'\n", key.display()),
    );
    key
}

/// Opens the pipe for writing, which waits until Verona opens it to read.
async fn read_begins(key: PathBuf) -> fs::File {
    let (opened, on_open) = tokio::sync::oneshot::channel();
    // Not a Tokio blocking thread: the test's runtime would wait for it even
    // if Verona never read the key.
    std::thread::spawn(move || opened.send(fs::OpenOptions::new().write(true).open(key)));
    timeout(DEADLINE, on_open)
        .await
        .expect("Verona reads the key file")
        .expect("the opening thread reports")
        .expect("open the pipe")
}

#[tokio::test]
async fn ctrl_c_waits_for_a_credential_step_that_it_cannot_kill() {
    // A token refresh is such a step. A key file that blocks stands in for it,
    // because a refresh needs a grant in the user's keychain.
    for args in [&["run", "Hello."][..], &["doctor"]] {
        let fixture = Fixture::new();
        let key = stuck_key(&fixture);
        let mut child = keyless(&fixture, args).spawn().expect("start verona");
        let mut writer = read_begins(key).await;
        signal(&child, "-INT");
        sleep(Duration::from_millis(500)).await;
        assert!(
            child.try_wait().expect("poll verona").is_none(),
            "{args:?} did not wait for the step"
        );
        writer
            .write_all(b"fixture-only-key\n")
            .expect("write the key");
        drop(writer);
        assert_interrupted(&finish(child).await);
    }
}

#[tokio::test]
async fn a_second_ctrl_c_ends_a_credential_step_that_does_not_finish() {
    for args in [&["run", "Hello."][..], &["doctor"]] {
        let fixture = Fixture::new();
        let key = stuck_key(&fixture);
        let mut child = keyless(&fixture, args).spawn().expect("start verona");
        let writer = read_begins(key).await;
        // Two signals that arrive together count as one, so repeat it. Verona
        // would give up by itself only after DEADLINE.
        timeout(DEADLINE, async {
            while child.try_wait().expect("poll verona").is_none() {
                signal(&child, "-INT");
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("a second Ctrl-C ends the command");
        assert_interrupted(&finish(child).await);
        drop(writer);
    }
}

#[tokio::test]
async fn ctrl_c_during_startup_kills_the_mcp_servers_already_started() {
    let fixture = Fixture::new();
    let server = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/server.py"
    ));
    let (ready, silent) = (fixture.root.join("ready"), fixture.root.join("silent"));
    // Neither shell exits when its input closes. The servers start in the
    // order of their names, each after the one before it has answered.
    let answers = format!("{}; \"$1\" \"$0\" legacy; sleep 60", record_pid(&ready));
    let never_answers = format!("{}; sleep 60", record_pid(&silent));
    configure(
        &fixture,
        &format!(
            "[mcp.servers.a]\ncommand='sh'\nargs={}\n[mcp.servers.b]\ncommand='sh'\nargs={}\n",
            json!(["-c", answers, server, python()]),
            json!(["-c", never_answers]),
        ),
    );
    let child = fixture
        .command(NOWHERE)
        .arg("Hello.")
        .spawn()
        .expect("start verona");
    let groups = [recorded_group(&ready).await, recorded_group(&silent).await];
    signal(&child, "-INT");
    assert_interrupted(&finish(child).await);
    for group in groups {
        group_ends(&group).await;
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn ctrl_c_during_startup_kills_the_sandbox_probe() {
    let fixture = Fixture::new();
    // The worker has to be outside the workspace.
    let outside = tempfile::tempdir().expect("worker directory");
    let (worker, probe) = (outside.path().join("worker"), outside.path().join("probe"));
    executable(&worker, &format!("{}\nsleep 60", record_pid(&probe)));
    configure(
        &fixture,
        &format!("[sandbox]\nenabled=true\nworker='{}'\n", worker.display()),
    );
    let child = fixture
        .command(NOWHERE)
        .arg("Hello.")
        .spawn()
        .expect("start verona");
    let group = recorded_group(&probe).await;
    signal(&child, "-INT");
    assert_interrupted(&finish(child).await);
    group_ends(&group).await;
}

/// The lock that every start of a session in the fixture's project takes.
fn start_lock(dir: &Path) -> Option<PathBuf> {
    let lock = dir.join("session-start.lock");
    if lock.is_file() {
        return Some(lock);
    }
    let entries = fs::read_dir(dir).expect("list the project data");
    entries
        .map(|entry| entry.expect("project data entry").path())
        .filter(|path| path.is_dir())
        .find_map(|path| start_lock(&path))
}

#[tokio::test]
async fn ctrl_c_ends_a_run_that_waits_for_another_session_to_start() {
    let fixture = Fixture::new();
    let model = model().await;
    let recorded = fixture.run(&model.uri(), "json").await;
    assert!(recorded.status.success(), "{recorded:?}");
    let lock = start_lock(&fixture.root.join("home")).expect("a session has started");
    let lock = fs::File::open(lock).expect("open the start lock");
    lock.try_lock().expect("hold the start lock");
    // Verona handles Ctrl-C by the time it runs the helper.
    let helper = fixture.root.join("helper");
    let prints_key = format!("{}; echo fixture-only-key", record_pid(&helper));
    configure(
        &fixture,
        &format!(
            "[credentials.anthropic]\nhelper={}\n",
            json!(["sh", "-c", prints_key])
        ),
    );
    let child = keyless(&fixture, &["run", "Hello."])
        .spawn()
        .expect("start verona");
    recorded_group(&helper).await;
    sleep(Duration::from_secs(1)).await;
    signal(&child, "-INT");
    assert_interrupted(&finish(child).await);
    drop(lock);
}

#[tokio::test]
async fn ctrl_c_ends_a_run_that_waits_for_an_attachment() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(0)
        .mount(&model)
        .await;
    let attachment = MockServer::start().await;
    let requested = std::sync::Arc::new(tokio::sync::Notify::new());
    let started = std::sync::Arc::clone(&requested);
    Mock::given(method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_raw("late attachment", "text/plain")
        })
        .expect(1)
        .mount(&attachment)
        .await;
    let fixture = Fixture::new();
    let child = fixture
        .command(&model.uri())
        .args(["--attach", &format!("{}/slow", attachment.uri()), "Hello."])
        .spawn()
        .expect("start verona");
    timeout(DEADLINE, requested.notified())
        .await
        .expect("Verona requests the attachment");
    signal(&child, "-INT");
    assert_interrupted(&finish(child).await);
}

#[tokio::test]
async fn ctrl_c_ends_a_command_whose_report_nobody_reads() {
    let fixture = Fixture::new();
    // The report is longer than a pipe holds, so writing it blocks.
    let roles: Vec<_> = (0..400)
        .map(|n| format!("[roles.r{n}]\ndescription='{}'\n", "long ".repeat(100)))
        .collect();
    configure(&fixture, &roles.concat());
    let mut child = fixture
        .subcommand(NOWHERE, "models")
        .args(["roles", "--json"])
        .spawn()
        .expect("start verona");
    let mut report = child.stdout.take().expect("piped stdout");
    timeout(DEADLINE, report.read_u8())
        .await
        .expect("Verona starts to report")
        .expect("read the report");
    signal(&child, "-INT");
    let output = finish(child).await;
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    drop(report);
}

#[tokio::test]
async fn ctrl_c_ends_a_run_that_waits_for_its_prompt() {
    // A shell starts a background job, such as `just ci &`, with SIGINT
    // ignored, and Verona would inherit that. This gives the signal its
    // default action back, says so and becomes Verona.
    const FOREGROUND: &str = r#"
import os, signal, sys
signal.signal(signal.SIGINT, signal.SIG_DFL)
os.write(1, b"!")
os.execv(sys.argv[1], sys.argv[1:])
"#;
    let fixture = Fixture::new();
    let mut child = fixture
        .process(NOWHERE, std::ffi::OsStr::new(&python()))
        .args([
            "-c",
            FOREGROUND,
            &verona_testkit::binary_path!("verona"),
            "run",
            "-",
        ])
        .spawn()
        .expect("start verona");
    let input = child.stdin.take();
    timeout(DEADLINE, child.stdout.as_mut().expect("piped").read_u8())
        .await
        .expect("SIGINT gets its default action")
        .expect("read the mark");
    sleep(Duration::from_millis(500)).await;
    signal(&child, "-INT");
    let output = finish(child).await;
    assert_eq!(output.status.signal(), Some(SIGINT), "{output:?}");
    drop(input);
}

#[tokio::test]
async fn ctrl_c_ends_a_run_that_asks_whether_to_trust_the_checkout() {
    // Runs the command on a terminal of its own, types Ctrl-C at the question
    // and exits with the signal that ended the command.
    const TERMINAL: &str = r#"
import os, pty, signal, sys
child, terminal = pty.fork()
if child == 0:
    # As in the test above.
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    os.execv(sys.argv[1], sys.argv[1:])
seen = b""
while b"Trust this checkout" not in seen:
    seen += os.read(terminal, 4096)
os.write(terminal, b"\x03")
try:
    while os.read(terminal, 4096):
        pass
except OSError:
    pass
_, status = os.waitpid(child, 0)
sys.exit(os.WTERMSIG(status) if os.WIFSIGNALED(status) else 100)
"#;
    let fixture = Fixture::new();
    fs::write(fixture.root.join(".mcp.json"), "{}").expect("project MCP manifest");
    let child = fixture
        .process(NOWHERE, std::ffi::OsStr::new(&python()))
        .args([
            "-c",
            TERMINAL,
            &verona_testkit::binary_path!("verona"),
            "run",
            "Hello.",
        ])
        .spawn()
        .expect("start verona on a terminal");
    let output = finish(child).await;
    assert_eq!(output.status.code(), Some(SIGINT), "{output:?}");
}
