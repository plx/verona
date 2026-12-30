//! What a failed login capture tells the log, the clients and the journal
//! (#1360).

use std::{fs, path::Path, sync::Arc};

use serde_json::{Value, json};
use verona_exec::{local::LocalEnvironment, login::LoginSettings, process::Shell};
use verona_model::id::{Seq, SessionId};
use verona_prompt::system::SystemPrompt;
use verona_protocol::event::{ClientEvent, NoticeLevel};
use verona_provider::adapter::Credentials;
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_testkit::{
    executable::write_executable,
    scripted::{Script, ScriptedProvider},
};
use verona_tools::registry::ToolRegistry;

use super::*;
use crate::{
    diagnostics::tests::{ALL_EVENTS, observe},
    r#loop::{LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
    session::SessionEnv,
};

/// Part of the shell's path, its output and its environment.
const PRIVATE: &str = "synthetic-private";

/// A project whose login shell writes a line to `starts` each time it runs.
struct Project {
    root: tempfile::TempDir,
    env: SessionEnv,
}

impl Project {
    fn new(script: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = format!(
            "#!/bin/sh\necho start >> starts\nexport SECRET={PRIVATE}\n\
             echo {PRIVATE}; echo {PRIVATE} >&2\n{script}\n"
        );
        write_executable(&root.path().join(PRIVATE), &source).unwrap();
        let journal = Arc::new(SqliteJournal::open_in_memory().unwrap());
        let env = SessionEnv::new(journal, Arc::new(MemoryObjectStore::new()));
        Self { root, env }
    }

    fn agent(&self, session: Session) -> AgentLoop {
        self.agent_with(session, &self.root.path().join(PRIVATE))
    }

    fn agent_with(&self, session: Session, shell: &Path) -> AgentLoop {
        let settings = LoginSettings {
            enabled: true,
            timeout_ms: verona_types::Millis::new(20_000).unwrap(),
            ..LoginSettings::default()
        };
        let local: SharedEnvironment = Arc::new(
            LocalEnvironment::new(self.root.path())
                .unwrap()
                .with_shell(Shell::new(shell, ["-c"]))
                .with_login_environment(settings, true, self.root.path()),
        );
        let tools = ToolRegistry::new();
        let setup = LoopSetup {
            adapter: Arc::new(ScriptedProvider::new(Script::new())),
            credentials: Credentials::None,
            preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
            tools: Arc::new(tools),
            environment: Some(EnvironmentHandle::new(local)),
            config: LoopConfig::new(ModelConfig::new("scripted")),
        };
        AgentLoop::start(session, setup).unwrap()
    }

    /// Opens a session that another process recorded.
    async fn reopen(&self, id: SessionId) -> AgentLoop {
        let env = self.env.clone();
        let session = tokio::task::spawn_blocking(move || Session::open(env, id));
        self.agent(session.await.unwrap().unwrap())
    }

    fn starts(&self) -> usize {
        let starts = self.root.path().join("starts");
        fs::read_to_string(starts).map_or(0, |text| text.lines().count())
    }
}

/// The stored form of each login snapshot of the session.
fn recorded(session: &Session) -> Vec<Value> {
    let journal = &session.env().journal;
    let rows = journal.read_events(&session.id(), Seq::ZERO).unwrap();
    rows.into_iter()
        .filter(|row| row.kind.as_str() == "snapshot.recorded")
        .map(|row| serde_json::from_value::<SnapshotRecorded>(row.data).unwrap())
        .filter(|snapshot| snapshot.source == SOURCE)
        .map(|snapshot| read_object(session, snapshot.snapshot_ref).unwrap())
        .collect()
}

/// The notices for the clients while the login environment is bound.
async fn notices(agent: &mut AgentLoop) -> Vec<String> {
    let mut events = agent.subscribe();
    agent.bind_login().await.unwrap();
    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let ClientEvent::Ephemeral(event) = event
            && let Ephemeral::Notice(notice) = event.event
        {
            assert_eq!(notice.level, NoticeLevel::Warning);
            notices.push(notice.text);
        }
    }
    notices
}

fn warnings() -> impl FnOnce(&[Value], &[&str]) {
    observe(ALL_EVENTS, "verona_core::r#loop::login", "WARN")
}

fn warning(failure: &str) -> Value {
    json!({
        "message": "no login environment; commands keep Verona's own environment",
        "failure": failure,
    })
}

fn notice(reason: &str) -> String {
    format!(
        "Commands in this session do not get the toolchain paths from your login shell: \
         {reason}. Start a new session to try again."
    )
}

#[tokio::test]
async fn a_failed_capture_is_told_once_and_not_repeated_when_the_session_resumes() {
    let project = Project::new("exit 8");
    let session = Session::create(project.env.clone()).unwrap();
    let id = session.id();
    let mut agent = project.agent(session);
    let check = warnings();
    assert_eq!(
        notices(&mut agent).await,
        [notice("the login shell exited with status 8")]
    );
    // A later turn has the environment already.
    assert_eq!(notices(&mut agent).await, [""; 0]);
    let failed = [
        json!({"status": "started"}),
        json!({"status": "failed", "cause": "exit_status"}),
    ];
    assert_eq!(recorded(agent.session()), failed);
    let head = agent.session().head();
    drop(agent);

    let mut agent = project.reopen(id).await;
    let reopened = agent.session().head();
    assert_eq!(notices(&mut agent).await, [""; 0]);
    assert_eq!(agent.session().head(), reopened);
    assert!(reopened >= head);
    assert_eq!(recorded(agent.session()), failed);
    assert_eq!(project.starts(), 1);
    check(&[warning("ExitStatus")], &[PRIVATE, "status 8"]);
}

#[tokio::test]
async fn the_reason_has_the_systems_error_but_not_the_path_of_the_shell() {
    let project = Project::new("");
    let session = Session::create(project.env.clone()).unwrap();
    let absent = project.root.path().join(format!("{PRIVATE}-absent"));
    let mut agent = project.agent_with(session, &absent);
    let check = warnings();
    assert_eq!(
        notices(&mut agent).await,
        [notice(
            "the login shell could not be run: No such file or directory (os error 2)"
        )]
    );
    assert_eq!(project.starts(), 0);
    check(
        &[warning("NotStarted: entity not found (os error 2)")],
        &[PRIVATE],
    );
}

#[test]
fn a_text_that_the_system_did_not_write_stays_out_of_the_reason() {
    let error = LoginError::Io {
        operation: "read the private login file",
        source: std::io::Error::new(std::io::ErrorKind::TimedOut, PRIVATE),
    };
    assert_eq!(
        reason(&error),
        "could not read the private login file: timed out"
    );
}

#[tokio::test]
async fn a_capture_that_got_lost_is_told_when_the_session_resumes() {
    let project = Project::new(r#"shift; exec /bin/sh -c "$@""#);
    let session = Session::create(project.env.clone()).unwrap();
    let id = session.id();
    let mut agent = project.agent(session);
    assert_eq!(notices(&mut agent).await, [""; 0]);
    drop(agent);
    fs::remove_dir_all(project.root.path().join("login")).unwrap();

    let check = warnings();
    for told in [
        vec![notice(
            "the private login file is missing: No such file or directory (os error 2)",
        )],
        vec![],
    ] {
        let mut agent = project.reopen(id).await;
        assert_eq!(notices(&mut agent).await, told);
        let recorded = recorded(agent.session());
        assert_eq!(recorded.len(), 3, "{recorded:?}");
        assert_eq!(
            recorded[2],
            json!({"status": "unavailable", "cause": "missing_file"})
        );
    }
    assert_eq!(project.starts(), 1);
    check(
        &[warning("MissingFile: entity not found (os error 2)")],
        &[PRIVATE],
    );
}

#[tokio::test]
async fn a_failure_that_another_version_recorded_stays_as_it_is() {
    for stored in [
        json!({"status": "failed"}),
        json!({"status": "unavailable"}),
        json!({"status": "timed_out"}),
        json!({"status": "failed", "cause": "from_a_later_version"}),
    ] {
        let project = Project::new("exit 8");
        let mut session = Session::create(project.env.clone()).unwrap();
        let id = session.id();
        let snapshot_ref = session.put_json(&stored).unwrap();
        let draft = EventDraft::new(
            session.next_id(),
            ActorRef::Harness,
            Payload::SnapshotRecorded(SnapshotRecorded {
                source: SOURCE.to_owned(),
                snapshot_ref,
                previous_ref: None,
            }),
        );
        session.commit(vec![draft]).unwrap();
        drop(session);

        let mut agent = project.reopen(id).await;
        let head = agent.session().head();
        let check = warnings();
        assert_eq!(notices(&mut agent).await, [""; 0]);
        check(&[], &[]);
        assert_eq!(agent.session().head(), head);
        assert_eq!(recorded(agent.session()), [stored]);
        assert_eq!(project.starts(), 0);
    }
}

#[tokio::test]
async fn an_interrupted_capture_records_that_it_was_interrupted() {
    let project = Project::new("exit 8");
    let mut session = Session::create(project.env.clone()).unwrap();
    record(&mut session, &LoginSnapshot::Started).unwrap();
    let mut agent = project.agent(session);
    let check = warnings();
    assert_eq!(
        notices(&mut agent).await,
        [notice(
            "an earlier run of the login shell for this session was interrupted"
        )]
    );
    check(&[warning("Interrupted")], &[PRIVATE]);
    assert_eq!(
        recorded(agent.session())[1],
        json!({"status": "failed", "cause": "interrupted"})
    );
    assert_eq!(project.starts(), 0);
}
