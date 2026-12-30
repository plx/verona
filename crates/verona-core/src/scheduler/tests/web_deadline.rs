//! One execution deadline covers the page and summarizer (#274), and
//! cancelling the fetch also stops its summarizer (#831).

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::{Instant, advance, sleep, timeout};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_tools::context::ToolTimeouts;
use verona_types::BilledTokens;

use super::*;
use crate::controls::read_object;
use crate::diagnostics::tests::observe_retries;
use crate::r#loop::{FailureRecord, ToolDeadline};
use crate::retry::{TransportAttempt, TransportOutcome};
use crate::roles::RoleProviders;

const LIMIT: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn no_new_allowance_after_a_slow_download() {
    let start = Instant::now();
    advance(Duration::from_millis(750)).await;
    let deadline = ToolDeadline::new(start, LIMIT);
    assert!(
        deadline
            .wait(sleep(Duration::from_millis(500)))
            .await
            .is_none()
    );
    assert!(
        deadline
            .wait(async { panic!("dispatched after expiry") })
            .await
            .is_none()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "the server answers one request and ends, at the latest with the test's runtime"
)]
pub(super) async fn page() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut stream).lines();
        assert!(
            lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .starts_with("GET / ")
        );
        while !lines.next_line().await.unwrap().unwrap().is_empty() {}
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                         Content-Length: 7\r\nConnection: close\r\n\r\nTuesday";
        stream.write_all(response).await.unwrap();
    });
    url
}

fn harness(script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
    harness_with(
        script,
        Arc::new(verona_tools_web::fetch::WebFetch::new().unwrap()),
    )
}

fn harness_with(script: Script, fetch: Arc<dyn Tool>) -> (AgentLoop, Arc<ScriptedProvider>) {
    harness_in(script, fetch, |setup| setup)
}

/// As [`harness_with`]. `add_tools` can add more tools.
pub(super) fn harness_in(
    script: Script,
    fetch: Arc<dyn Tool>,
    add_tools: impl FnOnce(LoopSetup) -> LoopSetup,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let adapter = Arc::new(ScriptedProvider::new(script));
    let mut providers = RoleProviders::new(verona_catalog::snapshot::bundled().unwrap());
    providers.register(
        "anthropic",
        Arc::<ScriptedProvider>::clone(&adapter),
        Credentials::None,
    );
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [roles.summarizer]
            [providers.priority]
            global = ["anthropic"]
            [providers.anthropic.roles.main]
            model = "claude-opus-5-5"
            [providers.anthropic.roles.summarizer]
            model = "claude-sonnet-4-6"
        })
        .load()
        .unwrap();
    let mut tools = ToolRegistry::new();
    tools.register(ToolOrigin::Builtin, fetch).unwrap();
    let session = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
    let setup = add_tools(LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&adapter),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
        tools: Arc::new(tools),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("claude-opus-5-5")),
    });
    let mut agent =
        AgentLoop::start_with_providers(session, setup, Some(&config), providers).unwrap();
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name("web_fetch")));
    agent
        .submit(&Item::text(Role::User, "Check the page."))
        .unwrap();
    (agent, adapter)
}

async fn times_out(
    summary: Turn,
    configure: impl FnOnce(&mut SchedulerConfig),
) -> (FailureRecord, TransportOutcome) {
    let fetch = Turn::new().tool_call(
        "page",
        "web_fetch",
        json!({"url": page().await, "prompt":"What day?"}),
    );
    let script = Script::new().turn(fetch).turn(summary).turn(
        Turn::new()
            .expect(RequestMatcher::tool_result("page"))
            .text("done"),
    );
    let (mut agent, adapter) = harness(script);
    configure(&mut agent.scheduler);
    let run = timeout(Duration::from_secs(6), agent.run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.operations.len(), 1);
    assert_eq!(run.invocations.len(), 3);
    adapter.assert_finished();
    let requests = adapter.canonical_requests();
    assert_eq!(requests.len(), 3);
    let last = serde_json::to_string(&requests[2]).unwrap();
    assert!(last.contains("timed out after 1s"));
    assert!(!last.contains("Tuesday"));
    let live = agent.session();
    let replay = Session::open(live.env().clone(), live.id()).unwrap();
    let op = replay.state().operations.get(run.operations[0]).unwrap();
    assert_eq!(op.state, OperationState::Failed);
    let invocation = replay.state().invocations.get(run.invocations[1]).unwrap();
    assert_eq!(invocation.transport_attempts.len(), 1);
    let attempt: TransportAttempt = read_object(&replay, invocation.transport_attempts[0]).unwrap();
    assert!(attempt.provider_health.is_none());
    let record: FailureRecord = read_object(&replay, invocation.error_ref.unwrap()).unwrap();
    assert!(!record.interrupted);
    assert_eq!(record.kind, verona_protocol::event::ErrorKind::Internal);
    assert!(record.message.contains("deadline"));
    (record, attempt.outcome)
}

#[tokio::test]
async fn global_deadline_preserves_known_usage_from_a_stalled_summary() {
    let delayed = Turn::new()
        .tokens(11, 3)
        .delay(Duration::from_secs(30))
        .text("Tuesday");
    let check = observe_retries();
    let (failure, outcome) = times_out(delayed, |config| config.timeout = LIMIT).await;
    // The deadline is the tool call's, so nobody gave up on the provider.
    check(&[], &[]);
    assert!(matches!(outcome, TransportOutcome::GaveUp { .. }));
    let usage = failure.partial.unwrap().usage;
    assert_eq!(usage.input_tokens, Some(BilledTokens::new(11)));
    assert_eq!(usage.output_tokens, Some(BilledTokens::new(3)));
}

#[tokio::test]
async fn tool_deadline_can_expire_during_the_server_requested_retry_delay() {
    let wait = Duration::from_secs(10);
    let busy = Turn::error(ProviderError::Overloaded {
        detail: ErrorDetail::new("busy"),
        retry_after: Some(wait),
        should_retry: None,
    });
    let (_, outcome) = times_out(busy, |config| {
        config.tool_timeouts.insert(
            "web_fetch".into(),
            ToolTimeouts {
                default: LIMIT,
                maximum: LIMIT,
            },
        );
    })
    .await;
    assert!(matches!(outcome, TransportOutcome::RetryScheduled {delay,..} if delay == wait));
}

/// The real fetch tool, whose call is cancelled shortly after it returns,
/// while its summarizer is still streaming.
struct CancelledAfterReturn(verona_tools_web::fetch::WebFetch);

#[async_trait]
impl Tool for CancelledAfterReturn {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn description(&self) -> &str {
        self.0.description()
    }

    fn input_schema(&self) -> Value {
        self.0.input_schema()
    }

    fn meta(&self) -> ToolMeta {
        self.0.meta()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the task cancels the context only after this call has returned"
    )]
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let result = self.0.call(ctx, args).await;
        let token = ctx.cancellation().clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(100)).await;
            token.cancel();
        });
        result
    }
}

#[tokio::test]
async fn cancelling_the_fetch_stops_its_summary() {
    let fetch = Turn::new().tool_call(
        "page",
        "web_fetch",
        json!({"url": page().await, "prompt":"What day?"}),
    );
    let stalled = Turn::new()
        .tokens(11, 3)
        .delay(Duration::from_secs(30))
        .text("Tuesday");
    let script = Script::new().turn(fetch).turn(stalled).turn(
        Turn::new()
            .expect(RequestMatcher::tool_result("page"))
            .text("done"),
    );
    let tool = CancelledAfterReturn(verona_tools_web::fetch::WebFetch::new().unwrap());
    let (mut agent, adapter) = harness_with(script, Arc::new(tool));
    let run = timeout(Duration::from_secs(6), agent.run())
        .await
        .expect("the summary stopped with its fetch")
        .unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.invocations.len(), 3);
    adapter.assert_finished();
    let requests = adapter.canonical_requests();
    let last = serde_json::to_string(&requests[2]).unwrap();
    assert!(last.contains("The summarizer could not answer"));
    assert!(!last.contains("Tuesday"));
    let live = agent.session();
    let replay = Session::open(live.env().clone(), live.id()).unwrap();
    let invocation = replay.state().invocations.get(run.invocations[1]).unwrap();
    let record: FailureRecord = read_object(&replay, invocation.error_ref.unwrap()).unwrap();
    assert!(!record.interrupted);
    // The cancellation reached the stream after it had begun.
    assert_eq!(record.message, "stream interrupted: cancelled");
    assert_eq!(
        record.partial.unwrap().usage.input_tokens,
        Some(BilledTokens::new(11))
    );
}
