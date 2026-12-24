//! What a client learns when it resumes a session while the provider that
//! failed is cooling down (#1458).
use super::*;
use verona_core::{api::Engine, roles::RoleProviders};
use verona_protocol::event::{Ephemeral, ErrorInfo};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_testkit::golden::FIXTURE_EPOCH_MILLIS;
use verona_types::time::{ManualClock, Timestamp};

/// An engine as a new process builds it: only the project's files tell it that
/// `one` failed before. `two` has no key.
fn engine(fixture: &Fixture, clock: &Arc<ManualClock>, one: &ScriptedProvider) -> Engine {
    let provider = Arc::new(one.clone());
    let mut roles = RoleProviders::new(verona_catalog::model::Catalog::default());
    roles.register("one", provider.clone(), Credentials::None);
    roles.set_unavailable("two", "checked TWO_KEY");
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [providers.priority]
            global = ["one", "two"]
            [providers.one.roles.main]
            model = "alpha"
            [providers.two.roles.main]
            model = "beta"
        })
        .load()
        .expect("configure the role");
    let store = ProjectStore::open(fixture.root.join("data"), Arc::new(ModelIndexer))
        .expect("open project")
        .with_clock(clock.clone());
    let project = SessionProjectAssigned {
        project_id: "demo".into(),
        basis: ProjectBasis::Declared,
        working_directory: None,
        source: None,
    };
    let setup = LoopSetup {
        adapter: provider,
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    };
    EngineBuilder::new(Arc::new(store), project, setup)
        .roles(roles)
        .config(config)
        .build()
}

async fn resume(engine: &Engine, session: SessionId, id: &str) -> SessionHandle {
    let command = Command::ResumeSession { session };
    let command = ClientCommand::new(id, command);
    engine.open(command).await.expect("resume the session")
}

/// Sends a message, and returns the error that the turn's event has.
async fn failed_turn(handle: &SessionHandle, id: &str) -> ErrorInfo {
    let after = handle.reader().head().expect("the session's head");
    let events = handle.reader().subscribe(after).await;
    let mut events = events.expect("subscribe to the session");
    let mut command = message(handle);
    command.id = id.into();
    handle.submit(command).await.expect("send a message");
    let error = async {
        loop {
            let event = events.try_next().await.expect("event").expect("open feed");
            if let ClientEvent::Ephemeral(frame) = event
                && let Ephemeral::Error { error } = frame.event
            {
                return error;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), error)
        .await
        .expect("the error of the turn")
}

#[tokio::test]
async fn a_resumed_session_names_each_provider_and_when_the_cooldown_ends() {
    let fixture = Fixture::new();
    let start_ms = i64::try_from(FIXTURE_EPOCH_MILLIS).expect("fixture time") + 250;
    let clock = Arc::new(ManualClock::new(Timestamp::from_millis(start_ms)));
    let refused = ProviderError::Network {
        detail: ErrorDetail::new("connection refused"),
        // One attempt, so the test does not wait for the retries.
        should_retry: Some(false),
    };
    let script = Script::new()
        .turn(Turn::error(refused))
        .turn(Turn::new().text("Back."));
    let provider = ScriptedProvider::new(script);
    let first = engine(&fixture, &clock, &provider);
    let handle = first.open(start()).await.expect("start a session");
    let session = handle.id();
    handle
        .submit(message(&handle))
        .await
        .expect("send a message");
    let failure = handle.wait_idle().await.expect_err("the provider is down");
    assert_eq!(failure.kind, ErrorKind::Network, "{failure:?}");
    let state = replayed(&handle).await;
    let failed = state.invocations.records().next().expect("the failed call");
    let invocation = failed.invocation_id();
    drop((handle, first));

    let next = engine(&fixture, &clock, &provider);
    let handle = resume(&next, session, "resume/1").await;
    let reported = failed_turn(&handle, "msg/2").await;
    assert_eq!(reported.kind, ErrorKind::RoleResolution);
    assert_eq!(
        reported.message,
        format!(
            "no provider can serve role `main` or its fallbacks: one: unavailable (network \
             failure on invocation {invocation} in session {session}, cooling down until \
             2026-01-01T00:00:31Z); two: unavailable (checked TWO_KEY)"
        )
    );
    // A caller that waits for the turn, such as the command line, gets the same.
    assert_eq!(handle.wait_idle().await.expect_err("no provider"), reported);
    let waited = handle.wait_idle_for_client().await;
    assert_eq!(waited.expect_err("no provider"), reported);

    // The provider is called again at the time that the error gave.
    clock.set(Timestamp::from_millis(start_ms - 250 + 31_000));
    let mut again = message(&handle);
    again.id = "msg/3".into();
    handle.submit(again).await.expect("send a message");
    handle.wait_idle().await.expect("the provider answers");
    provider.assert_finished();
}
