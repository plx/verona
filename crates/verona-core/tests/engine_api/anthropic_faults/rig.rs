//! One session, the server that answers it, and the clocks. Owned by #537.

use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};

use tokio::{task::yield_now, time::Instant};
use verona_core::r#loop::AgentLoop;
use verona_core::session::{Session, SessionEnv};
use verona_model::event::RawEvent;
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
use verona_provider::ratelimit::{Limits, RateLimits};
use verona_provider_anthropic::client::AnthropicClient;
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_types::time::{ManualClock, Timestamp};

use super::super::*;
use super::case::Reply;
use super::server::Server;

pub(super) struct Rig {
    pub(super) time: Time,
    /// The session's clock.
    pub(super) clock: Arc<ManualClock>,
    pub(super) env: SessionEnv,
    pub(super) session: SessionId,
    pub(super) server: Server,
    url: String,
    tool_runs: Arc<AtomicUsize>,
}

impl Rig {
    pub(super) async fn new(replies: Vec<Reply>) -> (Self, Session) {
        let time = Time::stop();
        let clock = Arc::new(ManualClock::new(Timestamp::from_millis(1_700_000_000_000)));
        let journal = SqliteJournal::open_in_memory().expect("open a journal");
        let env = SessionEnv::new(Arc::new(journal), Arc::new(MemoryObjectStore::new()))
            .with_clock(Arc::<ManualClock>::clone(&clock));
        let session = Session::create(env.clone()).expect("create a session");
        let (server, url) = Server::start(replies, env.clone(), session.id()).await;
        let rig = Self {
            time,
            clock,
            env,
            session: session.id(),
            server,
            url,
            tool_runs: Arc::default(),
        };
        (rig, session)
    }

    pub(super) fn head(&self) -> Seq {
        self.env
            .journal
            .head(&self.session)
            .expect("read the journal's head")
    }

    pub(super) fn rows(&self, after: Seq) -> Vec<RawEvent> {
        self.env
            .journal
            .read_events(&self.session, after)
            .expect("read the journal")
    }

    /// The journal's head, the number of requests and the tool's runs.
    pub(super) fn effects(&self) -> (Seq, usize, usize) {
        let tool_runs = self.tool_runs.load(Ordering::Relaxed);
        (self.head(), self.server.exchanges().len(), tool_runs)
    }

    pub(super) fn start_loop(&self, session: Session) -> AgentLoop {
        // Building a client reads the system's certificates. Every response
        // closes its connection, so the cases share nothing else.
        static HTTP: OnceLock<HttpClient> = OnceLock::new();
        let http = HTTP.get_or_init(|| {
            HttpClient::new(HttpConfig {
                proxy: ProxyConfig::Disabled,
                ..HttpConfig::default()
            })
            .expect("build the HTTP client")
        });
        let limits = RateLimits::new(Limits::default(), Duration::from_secs(30));
        let client = AnthropicClient::with_http(http.clone().with_rate_limits(limits));
        let mut tools = ToolRegistry::new();
        tools
            .register(
                ToolOrigin::Builtin,
                Arc::new(Mark(Arc::clone(&self.tool_runs))),
            )
            .expect("register the tool");
        let setup = LoopSetup {
            adapter: Arc::new(client.with_base_url(&*self.url).expect("a base URL")),
            credentials: Credentials::ApiKey("fake-key".to_owned().into()),
            preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
            tools: Arc::new(tools),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("fixture-model")),
        };
        AgentLoop::start(session, setup).expect("start the loop")
    }
}

/// How long a case may take in real time. A case takes a few hundredths of a
/// second, so only one that is stuck gets here.
const LIMIT: Duration = Duration::from_secs(20);

/// Longer than any cooldown that a failed run can start.
pub(super) const COOLDOWN: Duration = Duration::from_secs(120);

/// Tokio's paused clock. A paused clock jumps to the next timer whenever the
/// runtime waits for a socket, unless a blocking task runs. So one runs for
/// the whole case, and also notices a case that is stuck.
pub(super) struct Time {
    start: Instant,
    moved: Mutex<Duration>,
    stuck: Arc<AtomicBool>,
    /// Ends the blocking task on drop, also after a failed check.
    _open: mpsc::Sender<()>,
}

impl Time {
    fn stop() -> Self {
        let (open, closed) = mpsc::channel::<()>();
        let stuck = Arc::new(AtomicBool::new(false));
        let report = Arc::clone(&stuck);
        tokio::task::spawn_blocking(move || {
            if closed.recv_timeout(LIMIT) == Err(RecvTimeoutError::Timeout) {
                report.store(true, Ordering::Relaxed);
            }
        });
        Self {
            start: Instant::now(),
            moved: Mutex::default(),
            stuck,
            _open: open,
        }
    }

    /// Moves the clock, and lets everything that waited for it run.
    pub(super) async fn advance(&self, by: Duration) {
        *self.moved.lock().expect("no task panicked") += by;
        tokio::time::advance(by).await;
        for _ in 0..16 {
            yield_now().await;
        }
    }

    /// Lets the other tasks run once.
    pub(super) async fn step(&self, waiting_for: &str) {
        assert!(
            !self.stuck.load(Ordering::Relaxed),
            "stuck waiting for {waiting_for}"
        );
        yield_now().await;
    }

    pub(super) async fn until(&self, what: &str, done: impl Fn() -> bool + Send) {
        while !done() {
            self.step(what).await;
        }
    }

    /// Waits for `done`, while the other tasks run.
    pub(super) async fn finish<T: Send>(
        &self,
        what: &str,
        done: impl Future<Output = T> + Send,
    ) -> T {
        let mut done = pin!(done);
        loop {
            tokio::select! {
                biased;
                value = &mut done => return value,
                () = self.step(what) => {}
            }
        }
    }

    pub(super) fn assert_only_moved_here(&self) {
        assert_eq!(
            self.start.elapsed(),
            *self.moved.lock().expect("no task panicked"),
            "the clock moved by itself"
        );
    }
}

/// A tool that needs permission and counts its calls.
struct Mark(Arc<AtomicUsize>);

#[async_trait]
impl Tool for Mark {
    fn name(&self) -> &'static str {
        "mark"
    }
    fn description(&self) -> &'static str {
        "Count this call."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object", "properties":{"note":{"type":"string"}}})
    }
    fn meta(&self) -> verona_tools::meta::ToolMeta {
        verona_tools::meta::ToolMeta::conservative()
    }
    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::text("marked"))
    }
}
