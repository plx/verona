//! What [`Engine::suspend`] reports when a turn fails while it waits, and the
//! kind of a role error (#1388).

use super::*;
use crate::{
    r#loop::{InvocationFailure, LoopConfig},
    prepare::ModelConfig,
};
use futures::TryStreamExt;
use verona_content::item::{Item, Role};
use verona_model::session::ProjectBasis;
use verona_protocol::event::{ClientEvent, Ephemeral};
use verona_provider::adapter::Credentials;
use verona_store::catalog::ModelIndexer;
use verona_testkit::scripted::{Script, ScriptedProvider};
use verona_tools::registry::ToolRegistry;

fn store(dir: &Path) -> Arc<ProjectStore> {
    Arc::new(ProjectStore::open(dir, Arc::new(ModelIndexer)).unwrap())
}

fn builder(dir: &Path) -> EngineBuilder {
    let project = SessionProjectAssigned {
        project_id: "demo".into(),
        basis: ProjectBasis::Declared,
        working_directory: None,
        source: None,
    };
    let setup = LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(Script::new())),
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    };
    EngineBuilder::new(store(dir), project, setup)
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
}

#[tokio::test]
async fn a_stop_reports_a_failed_turn_that_no_client_heard_of() {
    let dir = tempfile::tempdir().unwrap();
    let engine = builder(dir.path()).build();
    let handle = open(&engine).await;
    // Without a message, the turn has nothing to send.
    let error = stop_as_the_turn_ends(&engine, &handle, |_| ())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.message, "the context is empty");
}

#[test]
fn an_internal_error_that_the_journal_reports_is_announced() {
    // A turn can end with this error at its limit of requests.
    let error = LoopError::Invocation {
        invocation: SystemIdGen.next_id(),
        reason: InvocationFailure::SearchWithdrawn,
    };
    assert!(announced(&error));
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
