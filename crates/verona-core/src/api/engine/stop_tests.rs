//! What [`Engine::suspend`] and the session's clients get when a turn fails
//! (#1388, #1440), and the kind of a role error.

use super::*;
use crate::{
    api::ApiError,
    r#loop::{InvocationFailure, LoopConfig},
    prepare::ModelConfig,
};
use futures::{StreamExt, TryStreamExt, stream::BoxStream};
use std::path::Path;
use verona_content::item::{Item, Role};
use verona_model::event::RawEvent;
use verona_model::refs::EventRef;
use verona_model::session::{ProjectBasis, SessionChildOf};
use verona_protocol::event::{ClientEvent, Durable, Ephemeral, InvocationOutcome};
use verona_provider::{
    adapter::Credentials,
    error::{ErrorDetail, ProviderError},
};
use verona_store::catalog::ModelIndexer;
use verona_store::journal::{Appended, JournalError, NewEvent, StoredEvent, WithinAppend};
use verona_store::objects::MemoryObjectStore;
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;

fn store(dir: &Path) -> Arc<ProjectStore> {
    Arc::new(ProjectStore::open(dir, Arc::new(ModelIndexer)).unwrap())
}

fn builder(dir: &Path) -> EngineBuilder {
    scripted(dir, Script::new())
}

fn scripted(dir: &Path, script: Script) -> EngineBuilder {
    let project = SessionProjectAssigned {
        project_id: "demo".into(),
        basis: ProjectBasis::Declared,
        working_directory: None,
        source: None,
    };
    EngineBuilder::new(store(dir), project, setup(script))
}

impl Engine {
    /// Include the tools installed at session start in scheduler tests (#766).
    pub(crate) fn test_registry(
        dir: &Path,
        session: Session,
        setup: LoopSetup,
    ) -> Arc<ToolRegistry> {
        let mut host = builder(dir);
        host.setup = setup;
        let engine = host.with_child_tools([]).with_archive_tools().build();
        let agent = engine.start(session, None, None).unwrap();
        Arc::clone(&agent.setup.tools)
    }
}

fn setup(script: Script) -> LoopSetup {
    LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(script)),
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    }
}

async fn open(engine: &Engine) -> SessionHandle {
    let command = Command::StartSession {
        cwd: None,
        controls: vec![],
    };
    let command = ClientCommand::new("start", command);
    engine.open(command).await.unwrap()
}

/// Runs a turn after `prepare`, and stops the engine when the turn has ended
/// and the session does not report it yet. The stop then finds a running turn,
/// and waits for its result.
async fn stop_as_the_turn_ends(
    engine: &Engine,
    handle: &SessionHandle,
    prepare: impl FnOnce(&mut Session) + Send + 'static,
) -> CommandResult {
    // The turn needs this lock to report its end.
    let mut writer = handle.inner.writer.lock().await;
    let mut agent = writer.take().unwrap();
    let agent = blocking::run("the test's commits", move || {
        prepare(agent.session_mut());
        agent
    });
    let agent = agent.await.unwrap();
    let steering = agent.steering();
    handle.launch(agent);
    // The stop waits for the lock before the turn does, so it gets it first.
    let mut stop = Box::pin(engine.suspend());
    assert!(futures::poll!(&mut stop).is_pending());
    // A turn takes no more work once it has ended.
    while steering.with_writer(|_| ()).await.is_ok() {}
    assert!(matches!(*handle.inner.phase.borrow(), RunState::Running(_)));
    drop(writer);
    stop.await
}

/// The events of `handle` from now on.
async fn follow(handle: &SessionHandle) -> BoxStream<'static, Result<ClientEvent, ApiError>> {
    let reader = handle.reader();
    let after = reader.clone().offload(SessionReader::head).await.unwrap();
    reader.subscribe(after).await.unwrap().boxed()
}

/// The errors that a client got: those of its events, and those of the failed
/// invocations. The events end when `engine` and `handle` are gone.
async fn told(
    engine: Engine,
    handle: SessionHandle,
    events: BoxStream<'static, Result<ClientEvent, ApiError>>,
) -> (Vec<ErrorInfo>, Vec<ErrorInfo>) {
    drop((engine, handle));
    let (mut turns, mut invocations) = (vec![], vec![]);
    for event in events.try_collect::<Vec<_>>().await.unwrap() {
        match event {
            ClientEvent::Ephemeral(event) => {
                if let Ephemeral::Error { error } = event.event {
                    turns.push(error);
                }
            }
            ClientEvent::Durable(event) => {
                if let Durable::InvocationFinished {
                    outcome: InvocationOutcome::Failed { error },
                    ..
                } = event.event
                {
                    invocations.push(error);
                }
            }
            ClientEvent::Rejected(rejection) => panic!("{rejection:?}"),
        }
    }
    (turns, invocations)
}

fn ask(session: &mut Session) {
    let item = Item::text(Role::User, "Hello.");
    session.receive_user_message(&item).unwrap();
}

#[tokio::test]
async fn a_stop_does_not_report_the_role_error_that_the_client_got() {
    let dir = tempfile::tempdir().unwrap();
    // The one registered provider has no model for `main`.
    let providers = RoleProviders::new(verona_catalog::snapshot::bundled().unwrap());
    let engine = builder(dir.path()).roles(providers).build();
    let handle = open(&engine).await;
    let after = handle.reader().head().unwrap();
    let mut events = handle.reader().subscribe(after).await.unwrap();

    let stop = stop_as_the_turn_ends(&engine, &handle, ask).await;

    let failure = handle.wait_idle().await.unwrap_err();
    assert!(
        failure
            .message
            .contains("no provider can serve role `main`"),
        "{failure:?}"
    );
    let reported = loop {
        if let ClientEvent::Ephemeral(event) = events.try_next().await.unwrap().unwrap()
            && let Ephemeral::Error { error } = event.event
        {
            break error;
        }
    };
    assert_eq!(reported.kind, ErrorKind::RoleResolution);
    stop.unwrap();
    // A caller that waits for the turn gets the same kind.
    assert_eq!(failure.kind, reported.kind);
}

#[tokio::test]
async fn a_stop_reports_a_turn_that_could_not_write_its_journal() {
    let dir = tempfile::tempdir().unwrap();
    let engine = builder(dir.path()).build();
    let handle = open(&engine).await;
    let events = follow(&handle).await;
    let (path, id) = (dir.path().to_owned(), handle.id());
    let error = stop_as_the_turn_ends(&engine, &handle, move |session| {
        ask(session);
        // Another writer moves the head, so the turn cannot commit.
        ask(&mut Session::open(SessionEnv::for_project(&store(&path)), id).unwrap());
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Storage, "{error:?}");
    assert!(
        error.message.contains("the journal's head moved"),
        "{error:?}"
    );
    // The client gets it too.
    assert_eq!(told(engine, handle, events).await, (vec![error], vec![]));
}

#[tokio::test]
async fn a_client_gets_the_error_of_a_failed_turn_and_a_stop_does_not_report_it() {
    let dir = tempfile::tempdir().unwrap();
    let engine = builder(dir.path()).build();
    let handle = open(&engine).await;
    let events = follow(&handle).await;
    // Without a message, the turn has nothing to send.
    stop_as_the_turn_ends(&engine, &handle, |_| ())
        .await
        .unwrap();
    let error = ErrorInfo::new(ErrorKind::Internal, "the context is empty");
    assert_eq!(handle.wait_idle().await, Err(error.clone()));
    assert_eq!(handle.wait_idle_for_client().await, Err(error.clone()));
    assert_eq!(told(engine, handle, events).await, (vec![error], vec![]));
}

#[tokio::test]
async fn a_failed_model_request_is_reported_only_by_its_own_event() {
    let dir = tempfile::tempdir().unwrap();
    let refused = ProviderError::InvalidRequest(ErrorDetail::new("no such model"));
    let script = Script::new().turn(Turn::error(refused));
    let engine = scripted(dir.path(), script).build();
    let handle = open(&engine).await;
    let events = follow(&handle).await;
    stop_as_the_turn_ends(&engine, &handle, ask).await.unwrap();
    let error = handle.wait_idle().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
    assert_eq!(handle.wait_idle_for_client().await, Err(error.clone()));
    assert_eq!(told(engine, handle, events).await, (vec![], vec![error]));
}

/// A journal that panics when the turn writes to it.
struct Broken;

impl Journal for Broken {
    fn head(&self, _: &SessionId) -> Result<Seq, JournalError> {
        panic!("a broken journal")
    }

    fn read(&self, _: &SessionId, _: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        panic!("a broken journal")
    }

    fn append_with(
        &self,
        _: &SessionId,
        _: Seq,
        _: &[NewEvent],
        _: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        panic!("a broken journal")
    }

    fn append_events(
        &self,
        _: &SessionId,
        _: Seq,
        _: &[RawEvent],
    ) -> Result<Appended, JournalError> {
        panic!("a broken journal")
    }
}

#[tokio::test]
async fn a_client_gets_an_error_when_the_writer_panics_and_a_stop_reports_it() {
    let dir = tempfile::tempdir().unwrap();
    let engine = builder(dir.path()).build();
    let handle = open(&engine).await;
    let events = follow(&handle).await;
    let error = stop_as_the_turn_ends(&engine, &handle, |session| {
        ask(session);
        session.set_journal(Arc::new(Broken));
    })
    .await
    .unwrap_err();
    assert_eq!(error.message, "session writer panicked");
    assert_eq!(told(engine, handle, events).await, (vec![error], vec![]));
}

#[test]
fn a_client_gets_an_error_when_a_child_cannot_save_its_result() {
    let journal = Arc::new(SqliteJournal::open_in_memory().unwrap());
    let env = SessionEnv::new(journal, Arc::new(MemoryObjectStore::new()));
    let mut session = Session::empty(env, SystemIdGen.next_id());
    let parent = SystemIdGen.next_id();
    let link = SessionChildOf {
        parent_session_id: parent,
        parent_attempt_id: None,
        cause: EventRef {
            session_id: parent,
            event_id: session.next_id(),
        },
    };
    // The session has no task from its parent that the result could answer.
    let created = [
        Payload::SessionCreated(SessionCreated {}),
        Payload::SessionChildOf(link),
    ]
    .map(|payload| EventDraft::new(session.next_id(), ActorRef::Harness, payload));
    session.commit(created.into()).unwrap();
    let mut agent = AgentLoop::start(session, setup(Script::new())).unwrap();
    let mut events = agent.subscribe();
    let outcome = RunOutcome {
        stop: crate::r#loop::LoopStop::EndTurn,
        invocations: vec![],
        operations: vec![],
        structured_output: None,
    };

    let error = finish_turn(&mut agent, Ok(outcome)).unwrap_err();
    assert!(error.broken);
    assert_eq!(error.client.message, "could not save the child's result");
    let ClientEvent::Ephemeral(event) = events.try_recv().unwrap() else {
        panic!("not an error")
    };
    let error = error.client;
    assert_eq!(event.event, Ephemeral::Error { error });

    // The loop has already reported its own error.
    finish_turn(&mut agent, Err(LoopError::EmptyContext)).unwrap_err();
    assert!(events.try_recv().is_err());
}

#[test]
fn an_internal_error_that_the_journal_reports_is_journaled() {
    // A turn can end with this error at its limit of requests.
    let error = LoopError::Invocation {
        invocation: SystemIdGen.next_id(),
        reason: InvocationFailure::SearchWithdrawn,
    };
    assert!(error.is_journaled());
    assert_eq!(error.kind(), ErrorKind::Internal);
    assert_eq!(run_error(error).kind, ErrorKind::Internal);
}

#[tokio::test]
async fn an_open_that_a_role_error_stops_has_the_kind_of_a_role_error() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder(dir.path());
    // Roles resolve against the catalog that the session recorded.
    let mut session = Session::create(SessionEnv::for_project(&builder.store)).unwrap();
    let catalog = session
        .put(&verona_types::MediaType::JSON, b"not a catalog")
        .unwrap();
    let config = &builder.setup.config;
    session
        .initialize_settings("scripted".into(), config, None, Some(catalog))
        .unwrap();
    let resume = Command::ResumeSession {
        session: session.id(),
    };
    drop(session);
    let engine = builder.build();
    let refused = engine.open(ClientCommand::new("resume", resume)).await;
    let error = refused.unwrap_err().error;
    assert_eq!(error.kind, ErrorKind::RoleResolution, "{error:?}");
}
