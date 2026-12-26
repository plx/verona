//! What happens when a client resumes a session while the provider that failed
//! is cooling down (#1458).
use super::*;
use verona_core::{
    api::Engine,
    prepare::FrozenModelConfig,
    retry::TransportAttempt,
    roles::{HealthChange, RecordedResolution, RoleProviders},
};
use verona_model::{id::ObjectRef, invocation::InvocationRecord};
use verona_protocol::event::{Ephemeral, ErrorInfo};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_roles::resolve::Trace;
use verona_testkit::golden::FIXTURE_EPOCH_MILLIS;
use verona_types::time::{ManualClock, Timestamp};

/// 2026-01-01T00:00:00Z.
fn epoch() -> Timestamp {
    Timestamp::from_millis(i64::try_from(FIXTURE_EPOCH_MILLIS).expect("fixture time"))
}

fn after(seconds: u64) -> Timestamp {
    epoch().saturating_add(Duration::from_secs(seconds))
}

/// An engine as a new process builds it: only the project's files tell it what
/// failed before. Without a second provider, `two` has no key.
fn engine(fixture: &Fixture, clock: &Arc<ManualClock>, providers: &[&ScriptedProvider]) -> Engine {
    let mut roles = RoleProviders::new(verona_catalog::model::Catalog::default());
    roles.set_unavailable("two", "checked TWO_KEY");
    for (name, provider) in ["one", "two"].into_iter().zip(providers) {
        roles.register(name, Arc::new((*provider).clone()), Credentials::None);
    }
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
        .with_clock(Arc::<ManualClock>::clone(clock));
    let project = SessionProjectAssigned {
        project_id: "demo".into(),
        basis: ProjectBasis::Declared,
        working_directory: None,
        source: None,
    };
    let setup = LoopSetup {
        adapter: Arc::new(providers[0].clone()),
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

/// A provider that answers with `turns`. Its adapter id is `name`.
fn provider(name: &str, turns: impl IntoIterator<Item = Turn>) -> ScriptedProvider {
    let info = verona_provider::adapter::AdapterInfo::new(name, "test");
    ScriptedProvider::new(Script::new().adapter_info(info).turns(turns))
}

/// The connection fails with `message`. There is one attempt, so that no test
/// waits for the retries.
fn unreachable(message: &str) -> Turn {
    Turn::error(ProviderError::Network {
        detail: ErrorDetail::new(message),
        should_retry: Some(false),
    })
}

fn answer(text: &str) -> Turn {
    Turn::new().text(text)
}

async fn resume(engine: &Engine, session: SessionId, id: &str) -> SessionHandle {
    let command = Command::ResumeSession { session };
    let command = ClientCommand::new(id, command);
    engine.open(command).await.expect("resume the session")
}

/// Sends a message and waits for the turn, as the command line does.
async fn turn(handle: &SessionHandle, id: &str) -> Result<(), ErrorInfo> {
    let mut command = message(handle);
    command.id = id.into();
    handle.submit(command).await.expect("send a message");
    handle.wait_idle().await.map(|_| ())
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

/// Each call that the session made to a provider, in order.
async fn calls(handle: &SessionHandle) -> Vec<InvocationRecord> {
    let state = replayed(handle).await;
    let mut calls: Vec<_> = state.invocations.records().cloned().collect();
    calls.sort_by_key(|call| call.input.observed_through_seq);
    calls
}

fn read<T: serde::de::DeserializeOwned>(handle: &SessionHandle, reference: ObjectRef) -> T {
    let object = handle.reader().object(reference).expect("read an object");
    serde_json::from_slice(&object.bytes).expect("decode the object")
}

/// Why the session chose the provider of `call`, as the journal records it.
fn choice(handle: &SessionHandle, call: &InvocationRecord) -> Vec<String> {
    let model: FrozenModelConfig = read(handle, call.input.model_config_ref);
    let role = model.role_resolution_ref.expect("a recorded role");
    let role: RecordedResolution = read(handle, role);
    let trace: Trace = read(handle, role.trace_ref);
    trace.to_string().lines().map(str::to_owned).collect()
}

/// The last attempt of `call`.
fn attempt(handle: &SessionHandle, call: &InvocationRecord) -> TransportAttempt {
    let attempt = call.transport_attempts.last().expect("an attempt");
    read(handle, *attempt)
}

#[tokio::test]
async fn a_resumed_session_names_each_provider_and_when_the_cooldown_ends() {
    let fixture = Fixture::new();
    let start_ms = epoch().as_millis() + 250;
    let clock = Arc::new(ManualClock::new(Timestamp::from_millis(start_ms)));
    let busy = ProviderError::Overloaded {
        detail: ErrorDetail::new("busy"),
        retry_after: None,
        // One attempt, so the test does not wait for the retries.
        should_retry: Some(false),
    };
    let provider = provider("one", [Turn::error(busy), answer("Back.")]);
    let first = engine(&fixture, &clock, &[&provider]);
    let handle = first.open(start()).await.expect("start a session");
    let session = handle.id();
    let failure = turn(&handle, "msg/1").await.expect_err("a busy provider");
    assert_eq!(failure.kind, ErrorKind::Overloaded, "{failure:?}");
    let invocation = calls(&handle).await[0].invocation_id();
    drop((handle, first));

    // Only a network failure lets a resumed session cut the wait short.
    clock.set(after(30));
    let next = engine(&fixture, &clock, &[&provider]);
    let handle = resume(&next, session, "resume/1").await;
    let reported = failed_turn(&handle, "msg/2").await;
    assert_eq!(reported.kind, ErrorKind::RoleResolution);
    assert_eq!(
        reported.message,
        format!(
            "no provider can serve role `main` or its fallbacks: one: unavailable (overloaded \
             on invocation {invocation} in session {session}, cooling down until \
             2026-01-01T00:00:31Z); two: unavailable (checked TWO_KEY)"
        )
    );
    // A caller that waits for the turn, such as the command line, gets the same.
    assert_eq!(handle.wait_idle().await.expect_err("no provider"), reported);
    let waited = handle.wait_idle_for_client().await;
    assert_eq!(waited.expect_err("no provider"), reported);

    // The provider is called again at the time that the error gave.
    clock.set(after(31));
    turn(&handle, "msg/3").await.expect("the provider answers");
    provider.assert_finished();
}

#[tokio::test]
async fn a_session_resumed_after_a_network_failure_calls_its_only_provider_at_once() {
    let pin = Control::ModelOverride {
        role: "main".into(),
        provider: "one".into(),
        model: "alpha".into(),
        effort: None,
    };
    for controls in [vec![], vec![pin]] {
        let pinned = !controls.is_empty();
        let fixture = Fixture::new();
        let clock = Arc::new(ManualClock::new(epoch()));
        let answers = ["Back.", "Still here.", "Hello."].map(answer);
        let turns = std::iter::once(unreachable("no route")).chain(answers);
        let provider = provider("one", turns);
        let first = engine(&fixture, &clock, &[&provider]);
        let command = Command::StartSession {
            cwd: None,
            controls,
        };
        let command = ClientCommand::new("start/1", command);
        let handle = first.open(command).await.expect("start a session");
        let session = handle.id();
        let failure = turn(&handle, "msg/1").await.expect_err("no connection");
        assert_eq!(failure.kind, ErrorKind::Network, "{failure:?}");
        drop((handle, first));

        clock.set(after(1));
        let next = engine(&fixture, &clock, &[&provider]);
        let handle = resume(&next, session, "resume/1").await;
        turn(&handle, "msg/2").await.expect("the provider answers");
        turn(&handle, "msg/3").await.expect("it answers again");
        let calls = calls(&handle).await;
        let [failed, back, ordinary] = &calls[..] else {
            panic!("three calls: {calls:?}")
        };

        // The journal says why the role had no provider and what followed.
        let begin = "role main (llm, requires none): try [one, two] (global priority)";
        let wait = format!(
            "  skip one: unavailable (network failure on invocation {} in session {session}, \
             cooling down until 2026-01-01T00:00:30Z)",
            failed.invocation_id()
        );
        let trace = choice(&handle, back);
        if pinned {
            let pins = "  session override pins main to one/alpha";
            let select = "  select one/alpha for main (session override, model not in catalog)";
            assert_eq!(trace, [begin, pins, &wait, begin, pins, select]);
            assert_eq!(choice(&handle, ordinary), [begin, pins, select]);
        } else {
            let no_key = "  skip two: unavailable (checked TWO_KEY)";
            let select = "  select one/alpha for main (role preference, model not in catalog)";
            assert_eq!(trace, [begin, &wait, no_key, begin, select]);
            assert_eq!(choice(&handle, ordinary), [begin, select]);
        }
        let Some(HealthChange::CoolingDown(outage)) = attempt(&handle, failed).provider_health
        else {
            panic!("a cooldown")
        };
        let recovered = HealthChange::Recovered(outage);
        assert_eq!(attempt(&handle, back).provider_health, Some(recovered));
        assert_eq!(attempt(&handle, ordinary).provider_health, None);

        // The recovery also holds for a session that was not resumed.
        let mut start = start();
        start.id = "start/2".into();
        let new = next.open(start).await.expect("start another session");
        turn(&new, "msg/4").await.expect("the provider answers");
        provider.assert_finished();
    }
}

#[tokio::test]
async fn a_provider_that_fails_again_after_a_resume_reports_its_error_and_cools_down() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::new(epoch()));
    let one = provider("one", [unreachable("first"), unreachable("again")]);
    let two = provider("two", [unreachable("other"), answer("Back.")]);
    let first = engine(&fixture, &clock, &[&one, &two]);
    let handle = first.open(start()).await.expect("start a session");
    let session = handle.id();
    turn(&handle, "msg/1").await.expect_err("no connection");
    let calls_of_both = || (one.requests().len(), two.requests().len());
    assert_eq!(calls_of_both(), (1, 1));
    drop((handle, first));

    // Both cooldowns end together, so the role's order decides. The person gets
    // the error of this one provider.
    clock.set(after(5));
    let next = engine(&fixture, &clock, &[&one, &two]);
    let handle = resume(&next, session, "resume/1").await;
    let failure = turn(&handle, "msg/2").await.expect_err("no connection");
    assert_eq!(failure.kind, ErrorKind::Network);
    assert_eq!(failure.message, "network error: again");
    assert_eq!(calls_of_both(), (2, 1));

    // The session is open now, and waits as after any failure.
    let failure = turn(&handle, "msg/3").await.expect_err("two cooldowns");
    assert_eq!(failure.kind, ErrorKind::RoleResolution);
    for end in [
        "one: unavailable (",
        "00:00:35Z)",
        "two: unavailable (",
        "00:00:30Z)",
    ] {
        assert!(failure.message.contains(end), "{failure:?}");
    }
    assert_eq!(calls_of_both(), (2, 1));
    drop((handle, next));

    // The cooldown of `two` ends first now.
    clock.set(after(6));
    let last = engine(&fixture, &clock, &[&one, &two]);
    let handle = resume(&last, session, "resume/2").await;
    turn(&handle, "msg/4").await.expect("the other one answers");
    assert_eq!(calls_of_both(), (2, 2));
    let calls = calls(&handle).await;
    let trace = choice(&handle, calls.last().expect("a call"));
    assert!(
        trace[4].starts_with("  skip one: unavailable (network failure on invocation"),
        "{trace:?}"
    );
    assert!(
        trace[5].starts_with("  select two/beta for main"),
        "{trace:?}"
    );
    one.assert_finished();
    two.assert_finished();
}

#[tokio::test]
async fn a_provider_that_works_goes_before_one_that_is_cooling_down() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::new(epoch()));
    let one = provider("one", [unreachable("first"), answer("Back.")]);
    let two = provider(
        "two",
        [answer("Hello."), answer("Hello."), unreachable("then")],
    );
    let first = engine(&fixture, &clock, &[&one, &two]);
    let handle = first.open(start()).await.expect("start a session");
    let session = handle.id();
    turn(&handle, "msg/1").await.expect("the other one answers");
    drop((handle, first));

    clock.set(after(1));
    let next = engine(&fixture, &clock, &[&one, &two]);
    let handle = resume(&next, session, "resume/1").await;
    turn(&handle, "msg/2").await.expect("the other one answers");
    assert_eq!(one.requests().len(), 1);

    // Once it fails too, the role has no provider left but the one that was
    // cooling down when the session was resumed.
    clock.set(after(2));
    turn(&handle, "msg/3").await.expect("the first one answers");
    one.assert_finished();
    two.assert_finished();
}

#[tokio::test]
async fn a_failure_after_the_end_of_a_cooldown_leads_to_the_provider_that_is_still_cooling_down() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::new(epoch()));
    let failures = [unreachable("first"), unreachable("again")];
    let one = provider("one", failures.into_iter().chain([answer("Back.")]));
    let two = provider("two", [unreachable("other"), unreachable("then")]);
    let first = engine(&fixture, &clock, &[&one, &two]);
    let handle = first.open(start()).await.expect("start a session");
    let session = handle.id();
    turn(&handle, "msg/1").await.expect_err("no connection");
    drop((handle, first));
    clock.set(after(5));
    let next = engine(&fixture, &clock, &[&one, &two]);
    let handle = resume(&next, session, "resume/1").await;
    turn(&handle, "msg/2").await.expect_err("no connection");
    drop((handle, next));

    // The cooldown of `two` is over, so it goes first, as without a resume. Its
    // failure is not one of an early call, so `one` is still called early.
    clock.set(after(31));
    let last = engine(&fixture, &clock, &[&one, &two]);
    let handle = resume(&last, session, "resume/2").await;
    turn(&handle, "msg/3").await.expect("the first one answers");
    one.assert_finished();
    two.assert_finished();
}

#[tokio::test]
async fn an_open_session_and_a_new_one_wait_after_a_network_failure() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::new(epoch()));
    let provider = provider("one", [unreachable("no route"), answer("Back.")]);
    let engine = engine(&fixture, &clock, &[&provider]);
    let handle = engine.open(start()).await.expect("start a session");
    let session = handle.id();
    turn(&handle, "msg/1").await.expect_err("no connection");
    clock.set(after(1));
    let failure = turn(&handle, "msg/2").await.expect_err("a cooldown");
    assert_eq!(failure.kind, ErrorKind::RoleResolution);
    // Another client resumes the session, but it was open all the time.
    let same = resume(&engine, session, "resume/1").await;
    let failure = turn(&same, "msg/3").await.expect_err("a cooldown");
    assert_eq!(failure.kind, ErrorKind::RoleResolution);
    let mut start = start();
    start.id = "start/2".into();
    let new = engine.open(start).await.expect("start another session");
    let failure = turn(&new, "msg/4").await.expect_err("a cooldown");
    assert_eq!(failure.kind, ErrorKind::RoleResolution);
    assert_eq!(provider.requests().len(), 1);

    // Once nobody has the session open, a client can resume it.
    drop((handle, same));
    let handle = resume(&engine, session, "resume/2").await;
    turn(&handle, "msg/5").await.expect("the provider answers");
    provider.assert_finished();
}
