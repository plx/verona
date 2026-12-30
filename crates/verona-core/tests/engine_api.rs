//! Complete scripted sessions driven by client commands alone (#116, #693).
//! `anthropic_faults` (#537) and `store_crash` (#536) work below that API.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the crash test reruns this binary as a writer child, each thread that stands in for another process or a server does one job and ends, at the latest with the test process, and each task is awaited, aborted or ends with the test's runtime"
)]

use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use futures::TryStreamExt;
use serde_json::{Value, json};
use verona_core::{
    api::{EngineBuilder, SessionHandle, SessionReader},
    r#loop::{LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
};
use verona_model::{
    id::{IdGen, Seq, SessionId, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_prompt::system::SystemPrompt;
use verona_protocol::{
    command::{ApprovalAnswer, ClientCommand, Command, Control, InputPart, PermissionMode},
    event::{ClientEvent, Durable, ErrorKind, ToolCallStatus},
};
use verona_provider::adapter::Credentials;
use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::{
    context::ToolContext,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::Tool,
};

/// The session's state, replayed on a blocking thread. A replay may not run
/// on an async worker.
async fn replayed(handle: &SessionHandle) -> verona_model::state::SessionState {
    handle
        .reader()
        .offload(SessionReader::state)
        .await
        .expect("replay the session")
}

/// A directory for an engine's project and workspace.
struct Fixture {
    root: PathBuf,
    /// Removes the directory on drop, unless another process owns it.
    _dir: Option<tempfile::TempDir>,
}
impl Fixture {
    /// A fixture in a fresh temporary directory, removed on drop.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create fixture directory");
        Self {
            root: dir.path().to_path_buf(),
            _dir: Some(dir),
        }
    }

    /// A fixture in `root`, which the test that created it removes.
    fn at(root: PathBuf) -> Self {
        Self { root, _dir: None }
    }
    fn builder(&self, script: Script) -> EngineBuilder {
        self.builder_with_provider(ScriptedProvider::new(script))
    }

    fn builder_with_provider(&self, provider: ScriptedProvider) -> EngineBuilder {
        self.configured_builder(provider, false)
    }

    fn configured_builder(&self, provider: ScriptedProvider, scope_tools: bool) -> EngineBuilder {
        self.builder_with_manuals(provider, scope_tools, &[])
    }

    fn builder_with_manuals(
        &self,
        provider: ScriptedProvider,
        scope_tools: bool,
        manuals: &[verona_model::capability::Manual],
    ) -> EngineBuilder {
        self.builder_with_catalog(provider, scope_tools, manuals, None)
    }

    fn builder_with_catalog(
        &self,
        provider: ScriptedProvider,
        scope_tools: bool,
        manuals: &[verona_model::capability::Manual],
        skills: Option<&verona_skills::discover::Discovery>,
    ) -> EngineBuilder {
        self.builder_with_tools(provider, self.fixture_tools(), scope_tools, manuals, skills)
    }

    fn fixture_tools(&self) -> ToolRegistry {
        let mut tools = ToolRegistry::new();
        tools
            .register(ToolOrigin::Builtin, Arc::new(Change(self.root.clone())))
            .expect("register tool");
        tools
    }

    fn builder_with_tools(
        &self,
        provider: ScriptedProvider,
        tools: ToolRegistry,
        scope_tools: bool,
        manuals: &[verona_model::capability::Manual],
        skills: Option<&verona_skills::discover::Discovery>,
    ) -> EngineBuilder {
        self.builder_with_resources(provider, tools, scope_tools, manuals, skills, None)
    }

    /// Freeze native packages alongside the other session inputs (#1586).
    fn builder_with_resources(
        &self,
        provider: impl verona_provider::adapter::ProviderAdapter + 'static,
        tools: ToolRegistry,
        scope_tools: bool,
        manuals: &[verona_model::capability::Manual],
        skills: Option<&verona_skills::discover::Discovery>,
        packages: Option<&verona_core::prepare::packages::FrozenPackages>,
    ) -> EngineBuilder {
        let store = self.project_store();
        let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools);
        if !manuals.is_empty() {
            preamble
                .index_manuals(store.objects().as_ref(), manuals)
                .expect("freeze fixture capability manuals");
        }
        if let Some(skills) = skills {
            preamble
                .index_skills(store.objects().as_ref(), skills, 8192)
                .expect("freeze installed skills");
        }
        self.builder_with_preamble(provider, tools, scope_tools, store, preamble, packages)
    }

    fn project_store(&self) -> Arc<ProjectStore> {
        Arc::new(
            ProjectStore::open(self.root.join("data"), Arc::new(ModelIndexer))
                .expect("open project"),
        )
    }

    fn builder_with_preamble(
        &self,
        provider: impl verona_provider::adapter::ProviderAdapter + 'static,
        tools: ToolRegistry,
        scope_tools: bool,
        store: Arc<ProjectStore>,
        mut preamble: RequestPreamble,
        packages: Option<&verona_core::prepare::packages::FrozenPackages>,
    ) -> EngineBuilder {
        if let Some(packages) = packages {
            preamble
                .pin_packages(store.objects().as_ref(), packages)
                .expect("freeze fixture packages");
            for mode in tools.iter().filter_map(|tool| tool.native_mode()) {
                preamble = preamble
                    .with_native_mode(mode, &verona_tools::schema::SchemaSubset::full("scripted"))
                    .unwrap();
            }
        }
        let setup = LoopSetup {
            adapter: Arc::new(provider),
            credentials: Credentials::None,
            preamble,
            tools: Arc::new(tools),
            environment: Some(verona_tools::context::EnvironmentHandle::new::<
                Arc<dyn verona_exec::env::Environment>,
            >(Arc::new(
                verona_exec::local::LocalEnvironment::new(&self.root)
                    .expect("open fixture workspace"),
            ))),
            config: LoopConfig::new(ModelConfig::new("scripted")),
        };
        let setup = if scope_tools {
            setup
                .with_scope_tools()
                .expect("register fixture scope tools")
        } else {
            setup
        };
        EngineBuilder::new(
            store,
            SessionProjectAssigned {
                project_id: "demo".into(),
                basis: ProjectBasis::Declared,
                working_directory: serde_json::from_value(json!(self.root)).unwrap(),
                source: None,
            },
            setup,
        )
    }
}
struct Change(PathBuf);
#[async_trait]
impl Tool for Change {
    fn name(&self) -> &'static str {
        "change"
    }
    fn description(&self) -> &'static str {
        "A tool that requires approval."
    }
    fn meta(&self) -> verona_tools::meta::ToolMeta {
        verona_tools::meta::ToolMeta::conservative()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        if let Some(name) = args["record"].as_str() {
            use std::io::Write;
            let mut effects = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.0.join("effects"))
                .expect("open effect record");
            writeln!(effects, "{name}").expect("record effect");
            effects.sync_all().expect("effect is on disk");
            if name == "uncertain" {
                std::fs::write(self.0.join("inside-tool"), b"ready").expect("signal parent");
                std::future::pending::<()>().await;
            }
        }
        Ok(ToolResult::text("done"))
    }
}

fn start() -> ClientCommand {
    ClientCommand::new(
        "start/1",
        Command::StartSession {
            cwd: None,
            controls: vec![],
        },
    )
}
fn message(handle: &SessionHandle) -> ClientCommand {
    ClientCommand::new(
        "msg/1",
        Command::SendMessage {
            session: handle.id(),
            content: vec![InputPart::text("Hello.")],
        },
    )
}

#[tokio::test]
async fn an_image_whose_media_type_does_not_validate_is_an_invalid_command() {
    let fixture = Fixture::new();
    let engine = fixture.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    let head = handle.reader().head().unwrap();
    // The protocol reads any string so that recorded parts still load, so
    // only the engine can reject it.
    let command: ClientCommand = serde_json::from_value(json!({
        "id": "image/1",
        "command": {
            "type": "send_message",
            "session": handle.id(),
            "content": [{"kind": "image", "media_type": "png", "data": "iVBORw0KGgo="}],
        },
    }))
    .unwrap();
    let rejected = handle.submit(command).await.unwrap_err();
    assert_eq!(rejected.error.kind, ErrorKind::InvalidCommand);
    assert_eq!(rejected.error.message, r#"invalid media type "png""#);
    assert_eq!(handle.reader().head().unwrap(), head);
}

#[tokio::test]
async fn suspending_prevents_new_work_and_leaves_idle_sessions_resumable() {
    let fixture = Fixture::new();
    let engine = fixture.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    let head = handle.reader().head().unwrap();
    let id = handle.id();
    engine.suspend().await.unwrap();
    engine.suspend().await.unwrap();
    assert_eq!(
        engine.open(start()).await.unwrap_err().error.kind,
        ErrorKind::InvalidCommand
    );
    assert_eq!(
        handle
            .submit(message(&handle))
            .await
            .unwrap_err()
            .error
            .kind,
        ErrorKind::InvalidCommand
    );
    assert_eq!(handle.reader().head().unwrap(), head);
    drop(handle);
    let next_engine = fixture.builder(Script::new()).build();
    let resumed = next_engine
        .open(ClientCommand::new(
            "reopen",
            Command::ResumeSession { session: id },
        ))
        .await
        .unwrap();
    assert_eq!(resumed.id(), id);
    assert!(resumed.reader().head().unwrap() > head);
}

#[tokio::test]
async fn an_engine_that_replaces_another_keeps_its_active_sessions() {
    let fixture = Fixture::new();
    let resume = |id| ClientCommand::new("reopen", Command::ResumeSession { session: id });
    let first = fixture
        .builder(Script::new().turn(Turn::new().text("first")))
        .build();
    let old = first.open(start()).await.unwrap();
    let second = fixture
        .builder(Script::new().turn(Turn::new().text("second")))
        .build_replacing(&first);
    assert!(second.active(old.id()).is_some());

    // The writer is not opened again, and keeps the setup it started with.
    let same = second.open(resume(old.id())).await.unwrap();
    same.submit(message(&same)).await.unwrap();
    assert!(old.wait_idle().await.unwrap().is_some());
    let start = Command::StartSession {
        cwd: None,
        controls: vec![],
    };
    let new = second
        .open(ClientCommand::new("start/2", start))
        .await
        .unwrap();
    assert_ne!(new.id(), old.id());
    new.submit(message(&new)).await.unwrap();
    assert!(new.wait_idle().await.unwrap().is_some());

    // Stopping the engine in use stops the sessions of the other one too.
    second.suspend().await.unwrap();
    for handle in [&old, &new] {
        let mut late = message(handle);
        late.id = "msg/late".into();
        let rejected = handle.submit(late).await.unwrap_err();
        assert_eq!(rejected.error.message, "the host is stopping");
    }
}

// Models another process that is starting a session in this project. It
// holds the start lock until the returned sender is dropped, or for ten
// seconds, so an open that blocks the test's own thread fails, not hangs.
fn hold_start_lock(f: &Fixture) -> std::sync::mpsc::Sender<()> {
    let path = f.root.join("data").join("session-start.lock");
    let (locked, wait) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .expect("open the start lock");
        lock.lock().expect("take the start lock");
        locked.send(()).expect("report the held lock");
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a dropped sender and a wait that is over both release the lock"
        )]
        let _ = released.recv_timeout(Duration::from_secs(10));
        drop(lock);
    });
    wait.recv().expect("the start lock is held");
    release
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn opens_waiting_for_another_process_leave_the_worker_free() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    let lock = hold_start_lock(&f);
    let opens = ["start/a", "start/b"].map(|id| {
        let engine = engine.clone();
        tokio::spawn(async move {
            let start = Command::StartSession {
                cwd: None,
                controls: vec![],
            };
            engine.open(ClientCommand::new(id, start)).await
        })
    });
    let ticks = Arc::new(AtomicUsize::new(0));
    let timer = tokio::spawn({
        let ticks = Arc::clone(&ticks);
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                ticks.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    // The timer shares the only worker with both opens.
    tokio::time::timeout(Duration::from_secs(10), async {
        while ticks.load(Ordering::Relaxed) < 10 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a waiting open held the only worker");
    assert!(opens.iter().all(|open| !open.is_finished()));
    drop(lock);
    let [a, b] = opens;
    let (a, b) = tokio::time::timeout(Duration::from_secs(10), async {
        (a.await.unwrap().unwrap(), b.await.unwrap().unwrap())
    })
    .await
    .expect("both opens finish once the other process is done");
    assert_ne!(a.id(), b.id());
    timer.abort();
}

// Models another process that indexes its own session in this project's
// catalog. It holds the catalog's write lock until the returned sender is
// dropped, or for ten seconds, and then rolls back.
fn hold_catalog_lock(f: &Fixture) -> std::sync::mpsc::Sender<()> {
    use verona_store::{
        catalog::{Catalog, CatalogFact, IndexError},
        journal::{Journal, NewEvent, SqliteJournal, StoredEvent},
        layout::CATALOG_FILE,
        schema::StoreOptions,
    };
    use verona_types::time::Timestamp;
    let path = f.root.join("data").join(CATALOG_FILE);
    let (locked, wait) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let catalog = Catalog::open(&path, &StoreOptions::default()).expect("open the catalog");
        let session = SystemIdGen.next_id::<SessionId>();
        let journal = SqliteJournal::open_in_memory().expect("open a journal");
        let event = NewEvent {
            id: SystemIdGen.next_id(),
            kind: "test.event".into(),
            schema_version: 1,
            recorded_at: Timestamp::from_millis(1),
            payload: Vec::new(),
        };
        journal
            .append(&session, Seq::ZERO, &[event])
            .expect("append");
        let released = std::sync::Mutex::new(released);
        let index = move |_: &StoredEvent| -> Result<Vec<CatalogFact>, IndexError> {
            locked.send(()).expect("report the held lock");
            let released = released.lock().expect("the release channel");
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a dropped sender and a wait that is over both release the lock"
            )]
            let _ = released.recv_timeout(Duration::from_secs(10));
            Err("the other process stopped".into())
        };
        let other = std::path::Path::new("other.db");
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the index function fails on purpose, to roll back"
        )]
        let _ = catalog.catch_up(&session, other, &journal, &index);
    });
    wait.recv().expect("the catalog lock is held");
    release
}

// Waits for a timer task to tick ten times. With one worker, a task that
// blocks the worker stops the timer, and the store's five-second busy
// timeout outlasts this wait.
async fn the_only_worker_stays_free() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ticks = Arc::new(AtomicUsize::new(0));
    let timer = tokio::spawn({
        let ticks = Arc::clone(&ticks);
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                ticks.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while ticks.load(Ordering::Relaxed) < 10 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a waiting commit held the only worker");
    timer.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn an_idle_writer_waiting_for_another_process_leaves_the_worker_free() {
    let f = Fixture::new();
    let engine = f
        .builder(Script::new().turn(Turn::new().text("done")))
        .build();
    let handle = engine.open(start()).await.unwrap();
    let lock = hold_catalog_lock(&f);
    // Receiving the message commits, and its catalog update waits.
    let submit = tokio::spawn({
        let handle = handle.clone();
        async move { handle.submit(message(&handle)).await }
    });
    the_only_worker_stays_free().await;
    assert!(!submit.is_finished());
    drop(lock);
    submit.await.unwrap().unwrap();
    handle.wait_idle().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_running_writer_waiting_for_another_process_leaves_the_worker_free() {
    let f = Fixture::new();
    let (requested, request) = tokio::sync::oneshot::channel();
    let (locked, lock_held) = std::sync::mpsc::channel::<()>();
    let pause = std::sync::Mutex::new(Some((requested, lock_held)));
    // Pauses the turn until the catalog is locked, so the commit of the
    // response waits for it.
    let matcher = verona_testkit::scripted::Matcher::new("a paused request", move |_| {
        if let Some((requested, lock_held)) = pause.lock().expect("pause").take() {
            requested.send(()).expect("report the request");
            lock_held
                .recv_timeout(Duration::from_secs(10))
                .expect("the catalog is locked");
        }
        true
    });
    let engine = f
        .builder(Script::new().turn(Turn::new().expect(matcher).text("done")))
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    request.await.unwrap();
    let lock = hold_catalog_lock(&f);
    locked.send(()).unwrap();
    let idle = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait_idle().await }
    });
    the_only_worker_stays_free().await;
    assert!(!idle.is_finished());
    drop(lock);
    let outcome = idle.await.unwrap().unwrap().unwrap();
    assert_eq!(outcome.invocations.len(), 1);
}

// Models another process that writes to this session's database. It holds the
// database's write lock until the returned sender is dropped, or for ten
// seconds, and then rolls back.
fn hold_session_lock(f: &Fixture, session: SessionId) -> std::sync::mpsc::Sender<()> {
    use verona_store::{
        journal::{Journal, JournalError, SqliteJournal},
        layout::session_file,
    };
    let path = f.root.join("data").join(session_file(&session));
    let (locked, wait) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let journal = SqliteJournal::open(&path).expect("open the session's journal");
        let head = journal.head(&session).expect("the session's head");
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the append fails on purpose, to roll back"
        )]
        let _ = journal.append_with(&session, head, &[], &mut |_, _| {
            locked.send(()).expect("report the held lock");
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a dropped sender and a wait that is over both release the lock"
            )]
            let _ = released.recv_timeout(Duration::from_secs(10));
            Err(JournalError::OutOfRange("the other process stopped"))
        });
    });
    wait.recv().expect("the session's write lock is held");
    release
}

// A commit that waits for another process keeps the session's connection, so
// every read of that session waits behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reads_that_wait_for_a_commit_leave_the_worker_free() {
    use futures::StreamExt;
    use verona_protocol::wire::{FeedItem, Subscribe, WireEngine};

    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    let session = handle.id();
    let reader = handle.reader();
    let lock = hold_session_lock(&f, session);
    let submit = |id: &'static str, mode| {
        let handle = handle.clone();
        let control = Control::PermissionMode { mode };
        let command = ClientCommand::new(id, Command::SetControl { session, control });
        tokio::spawn(async move { handle.submit(command).await })
    };
    let first = submit("mode/a", PermissionMode::Plan);
    the_only_worker_stays_free().await;
    // The search for this command's receipt reads the journal.
    let second = submit("mode/b", PermissionMode::AcceptEdits);
    let after = Seq::ZERO;
    let feed = tokio::spawn(async move {
        let request = Subscribe { session, after };
        let mut feed = engine.subscribe(request, false).await.unwrap().feed;
        feed.next().await
    });
    let state = tokio::spawn({
        let reader = reader.clone();
        async move { reader.offload(SessionReader::state).await }
    });
    the_only_worker_stays_free().await;
    assert!(!first.is_finished() && !second.is_finished());
    assert!(!feed.is_finished() && !state.is_finished());
    drop(lock);
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert!(matches!(
        feed.await.unwrap(),
        Some(Ok(FeedItem::Event(event))) if event.kind() == "session_started"
    ));
    state.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_resume_waiting_for_another_process_holds_back_commands_and_not_the_worker() {
    let f = Fixture::new();
    let engine = f
        .builder(Script::new().turn(Turn::new().text("done")))
        .build();
    let handle = engine.open(start()).await.unwrap();
    let session = handle.id();
    let lock = hold_catalog_lock(&f);
    let resume = tokio::spawn(async move {
        let resume = Command::ResumeSession { session };
        engine.open(ClientCommand::new("resume", resume)).await
    });
    the_only_worker_stays_free().await;
    let submit = tokio::spawn({
        let handle = handle.clone();
        async move { handle.submit(message(&handle)).await }
    });
    the_only_worker_stays_free().await;
    assert!(!resume.is_finished() && !submit.is_finished());
    drop(lock);
    resume.await.unwrap().unwrap();
    submit.await.unwrap().unwrap();
    handle.wait_idle().await.unwrap();
    let head = handle.reader().offload(SessionReader::head).await.unwrap();
    let transcript = handle
        .reader()
        .offload(move |reader| reader.transcript(Seq::ZERO, head))
        .await
        .unwrap();
    let kinds: Vec<_> = transcript.iter().map(ClientEvent::kind).collect();
    assert_eq!(
        kinds,
        [
            "session_started",
            "session_resumed",
            "message_received",
            "invocation_started",
            "invocation_finished"
        ]
    );
}

#[tokio::test]
async fn suspending_waits_for_an_open_in_progress() {
    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    let lock = hold_start_lock(&f);
    let mut open = Box::pin(engine.open(start()));
    assert!(futures::poll!(&mut open).is_pending());
    let mut suspend = Box::pin(engine.suspend());
    assert!(futures::poll!(&mut suspend).is_pending());
    drop(lock);
    let handle = open.await.unwrap();
    suspend.await.unwrap();
    assert_eq!(
        handle
            .submit(message(&handle))
            .await
            .unwrap_err()
            .error
            .kind,
        ErrorKind::InvalidCommand
    );
    assert_eq!(
        engine.open(start()).await.unwrap_err().error.kind,
        ErrorKind::InvalidCommand
    );
}

#[tokio::test]
async fn commands_drive_a_session_and_replay_after_restart() {
    let f = Fixture::new();
    let engine = f
        .builder(Script::new().turn(Turn::new().text("done")))
        .build();
    let handle = engine.open(start()).await.unwrap();
    let id = handle.id();
    let live = handle.reader().subscribe(Seq::ZERO).await.unwrap();
    let checkpoint = handle.reader().head().unwrap();
    let other = handle.reader().subscribe(checkpoint).await.unwrap();
    let (first, duplicate) = tokio::join!(
        handle.submit(message(&handle)),
        handle.submit(message(&handle))
    );
    first.unwrap();
    duplicate.unwrap();
    handle.wait_idle().await.unwrap();
    let control = ClientCommand::new(
        "control/2",
        Command::SetControl {
            session: id,
            control: Control::PermissionMode {
                mode: PermissionMode::Plan,
            },
        },
    );
    handle.submit(control.clone()).await.unwrap();
    let state = replayed(&handle).await;
    assert_eq!(state.invocations.records().count(), 1);
    assert_eq!(engine.open(start()).await.unwrap().id(), id);
    drop(handle);
    drop(engine);
    let events: Vec<_> = live.try_collect().await.unwrap();
    assert!(events.iter().any(|e| e.kind() == "text_delta"));
    let durable: Vec<_> = events.into_iter().filter(ClientEvent::is_durable).collect();
    let suffix: Vec<_> = other
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .filter(ClientEvent::is_durable)
        .collect();
    assert_eq!(
        suffix,
        durable
            .iter()
            .filter(|e| e.seq().unwrap() > checkpoint)
            .cloned()
            .collect::<Vec<_>>()
    );
    let engine = f.builder(Script::new()).build();
    let handle = engine.open(start()).await.unwrap();
    assert_eq!(handle.id(), id);
    assert_eq!(replayed(&handle).await, state);
    handle.submit(message(&handle)).await.unwrap();
    handle.submit(control).await.unwrap();
    assert_eq!(replayed(&handle).await, state);
    let resume = ClientCommand::new("resume/1", Command::ResumeSession { session: id });
    let reader = engine.open(resume.clone()).await.unwrap().reader();
    let head = reader.head().unwrap();
    engine.open(resume).await.unwrap();
    assert_eq!(reader.head().unwrap(), head);
    let stream = reader.subscribe(Seq::ZERO).await.unwrap();
    drop(handle);
    let replay: Vec<_> = stream.try_collect().await.unwrap();
    assert_eq!(&replay[..durable.len()], &durable);
    assert_eq!(replay.len(), durable.len() + 1);
    assert!(
        matches!(replay.last(),Some(ClientEvent::Durable(e)) if e.event.kind()=="session_resumed" && e.command.as_ref().unwrap().as_str()=="resume/1")
    );
}

#[tokio::test]
async fn an_approval_answer_reaches_the_active_writer_and_a_late_client_sees_the_question() {
    let f = Fixture::new();
    let script = Script::new()
        .turn(Turn::new().tool_call("call-1", "change", json!({})))
        .turn(Turn::new().text("settled"));
    let engine = f.builder(script).interactive_approvals().build();
    let handle = engine.open(start()).await.unwrap();
    let mut requests = handle.approvals();
    let live = handle.reader().subscribe(Seq::ZERO).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    let questions =
        tokio::time::timeout(Duration::from_secs(5), requests.wait_for(|q| !q.is_empty()))
            .await
            .unwrap()
            .unwrap()
            .clone();
    assert_eq!(handle.approvals().borrow().len(), 1);
    assert_eq!(questions[0].tool, "change");
    let answer = ClientCommand::new(
        "answer-1",
        Command::AnswerApproval {
            session: handle.id(),
            approval: questions[0].id.clone(),
            answer: ApprovalAnswer::Deny {
                message: Some("No".into()),
            },
        },
    );
    handle.submit(answer.clone()).await.unwrap();
    handle.submit(answer).await.unwrap();
    assert!(handle.approvals().borrow().is_empty());
    let error = handle
        .submit(ClientCommand::new(
            "wrong",
            Command::AnswerApproval {
                session: handle.id(),
                approval: "missing".into(),
                answer: ApprovalAnswer::AllowOnce,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.error.kind, ErrorKind::UnknownApproval);
    handle.wait_idle().await.unwrap();
    drop(handle);
    let all: Vec<_> = live.try_collect().await.unwrap();
    assert!(all.iter().any(|e| matches!(e,ClientEvent::Durable(e) if matches!(&e.event,Durable::ToolCallFinished{status:ToolCallStatus::Denied,..}))));
}

#[tokio::test]
async fn independent_engines_respect_the_writer_lease_and_reuse_the_original_start() {
    let f = Fixture::new();
    let one = f
        .builder(Script::new().turn(Turn::new().text("owner is intact")))
        .build();
    let two = f.builder(Script::new()).build();
    let owner = one.open(start()).await.unwrap();
    let id = owner.id();
    let before = owner.reader().head().unwrap();
    let resume = ClientCommand::new("resume-another", Command::ResumeSession { session: id });
    for cmd in [start(), resume.clone()] {
        let rejected = two.open(cmd.clone()).await.unwrap_err();
        assert_eq!(rejected.command, cmd.id);
        assert_eq!(rejected.error.kind, ErrorKind::InvalidCommand);
        assert!(rejected.error.message.contains("active writer"));
    }
    assert_eq!(owner.reader().head().unwrap(), before);
    owner.submit(message(&owner)).await.unwrap();
    owner.wait_idle().await.unwrap();
    drop(owner);
    let acquired = two.open(start()).await.unwrap();
    assert_eq!(acquired.id(), id);
    two.open(resume).await.unwrap();
    assert_eq!(replayed(&acquired).await.invocations.records().count(), 1);
}

#[tokio::test]
async fn rejecting_a_sealed_session_returns_its_writer_lease_without_appending() {
    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    let owner = engine.open(start()).await.unwrap();
    let id = owner.id();
    let reader = owner.reader();
    let store = ProjectStore::open(f.root.join("data"), Arc::new(ModelIndexer)).unwrap();
    drop(owner);
    store.archive_session(id, reader.head().unwrap()).unwrap();
    let sealed = reader.head().unwrap();
    let error = engine
        .open(ClientCommand::new(
            "resume-sealed",
            Command::ResumeSession { session: id },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.error.kind, ErrorKind::InvalidCommand);
    assert!(error.error.message.contains("sealed"));
    let _lease = store.reserve_session(id).unwrap();
    assert_eq!(reader.head().unwrap(), sealed);
}

#[tokio::test]
async fn active_controls_input_and_interrupt_commit_without_waiting_for_an_approval() {
    let f = Fixture::new();
    let engine = f
        .builder(Script::new().turn(Turn::new().tool_call("call-1", "change", json!({}))))
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    let id = handle.id();
    let mut requests = handle.approvals();
    handle.submit(message(&handle)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), requests.wait_for(|q| !q.is_empty()))
        .await
        .unwrap()
        .unwrap();
    let reader = handle.reader();
    let head = reader.head().unwrap();
    let actions = [
        ClientCommand::new(
            "input-2",
            Command::SendMessage {
                session: id,
                content: vec![InputPart::text("During approval.")],
            },
        ),
        ClientCommand::new(
            "control-2",
            Command::SetControl {
                session: id,
                control: Control::PermissionMode {
                    mode: PermissionMode::Plan,
                },
            },
        ),
        ClientCommand::new("interrupt", Command::Interrupt { session: id }),
    ];
    for command in actions.clone() {
        tokio::time::timeout(Duration::from_secs(5), handle.submit(command))
            .await
            .unwrap()
            .unwrap();
    }
    handle.wait_idle().await.unwrap();
    assert!(requests.borrow().is_empty());
    let interrupted = reader.head().unwrap();
    for command in actions {
        handle.submit(command).await.unwrap();
    }
    assert_eq!(reader.head().unwrap(), interrupted);
    let live = reader.subscribe(head).await.unwrap();
    drop(handle);
    let events: Vec<_> = live.try_collect().await.unwrap();
    assert!(events.iter().any(|e|matches!(e,ClientEvent::Durable(e) if e.command.as_ref().is_some_and(|id|id.as_str()=="input-2"))));
    assert!(events.iter().any(|e|matches!(e,ClientEvent::Durable(e) if e.command.as_ref().is_some_and(|id|id.as_str()=="control-2"))));
}

#[tokio::test]
async fn rejected_commands_leave_the_project_and_session_unmodified() {
    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    let bad = ClientCommand::new(
        "bad-start",
        Command::StartSession {
            cwd: Some(f.root.join("elsewhere").try_into().unwrap()),
            controls: vec![],
        },
    );
    let error = engine.open(bad).await.unwrap_err();
    assert_eq!(error.error.kind, ErrorKind::InvalidCommand);
    assert!(error.session.is_none());
    let store = ProjectStore::open(f.root.join("data"), Arc::new(ModelIndexer)).unwrap();
    assert_eq!(store.session_ids().unwrap(), Vec::<SessionId>::new());
    let missing = SystemIdGen.next_id::<SessionId>();
    let error = engine
        .open(ClientCommand::new(
            "open-missing",
            Command::ResumeSession { session: missing },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.error.kind, ErrorKind::UnknownSession);
    let handle = engine.open(start()).await.unwrap();
    let head = handle.reader().head().unwrap();
    let commands = [
        ClientCommand::new(
            "wrong-session",
            Command::SendMessage {
                session: missing,
                content: vec![InputPart::text("no")],
            },
        ),
        ClientCommand::new(
            "idle-interrupt",
            Command::Interrupt {
                session: handle.id(),
            },
        ),
        ClientCommand::new(
            "unsupported",
            Command::Shutdown {
                session: Some(handle.id()),
            },
        ),
    ];
    for command in commands {
        let error = handle.submit(command.clone()).await.unwrap_err();
        assert_eq!(error.command, command.id);
        assert_eq!(error.session, command.command.session());
        assert_eq!(error.error.kind, ErrorKind::InvalidCommand);
    }
    assert_eq!(handle.reader().head().unwrap(), head);
}

#[tokio::test]
async fn a_start_takes_the_configured_workspace_also_with_a_dot_component() {
    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    for (id, cwd) in [("same", f.root.clone()), ("dotted", f.root.join("."))] {
        let cwd = Some(cwd.try_into().unwrap());
        let controls = vec![];
        let start = Command::StartSession { cwd, controls };
        engine.open(ClientCommand::new(id, start)).await.unwrap();
    }
}

/// A host could record a relative directory before #770.
#[tokio::test]
async fn a_session_with_a_relative_working_directory_resumes_and_runs() {
    use verona_store::journal::Journal as _;

    let f = Fixture::new();
    let store = ProjectStore::open(f.root.join("data"), Arc::new(ModelIndexer)).unwrap();
    let session = SystemIdGen.next_id();
    let relative = verona_store::sessions::SessionStart {
        project: SessionProjectAssigned {
            project_id: "demo".into(),
            basis: ProjectBasis::Declared,
            working_directory: serde_json::from_value(json!("work/demo")).unwrap(),
            source: None,
        },
        config: vec![],
        title: None,
    };
    store.create_session(session, relative).unwrap();
    let stored = |store: &ProjectStore| store.read_events(&session, Seq::ZERO).unwrap()[1].clone();
    let before = stored(&store);

    let engine = f
        .builder(Script::new().turn(Turn::new().text("done")))
        .build();
    let handle = engine
        .open(ClientCommand::new(
            "reopen",
            Command::ResumeSession { session },
        ))
        .await
        .unwrap();
    handle.submit(message(&handle)).await.unwrap();
    assert!(handle.wait_idle().await.unwrap().is_some());
    let state = replayed(&handle).await;
    assert_eq!(state.session.working_directory(), None);
    let recorded = state.session.recorded_working_directory().unwrap();
    assert_eq!(recorded.as_str(), "work/demo");
    assert_eq!(stored(&store), before);
}

#[tokio::test]
async fn startup_controls_and_config_select_a_registered_provider() {
    let f = Fixture::new();
    let selected = Arc::new(ScriptedProvider::new(
        Script::new().turn(Turn::new().text("alternate model")),
    ));
    let mut providers =
        verona_core::roles::RoleProviders::new(verona_catalog::model::Catalog::default());
    providers.register(
        "alternate",
        Arc::<ScriptedProvider>::clone(&selected),
        Credentials::None,
    );
    let config = verona_config::load::Loader::new()
        .defaults(toml::toml! {
            [roles.secondary]
            params = {}
            [providers.alternate.roles.secondary]
            model = "alternate-model"
            [providers.priority]
            global = ["alternate"]
        })
        .load()
        .unwrap();
    let engine = f
        .builder(Script::new())
        .roles(providers)
        .config(config)
        .build();
    let handle = engine
        .open(ClientCommand::new(
            "create-alt",
            Command::StartSession {
                cwd: None,
                controls: vec![Control::Role {
                    role: "secondary".into(),
                }],
            },
        ))
        .await
        .unwrap();
    let events = handle.reader().subscribe(Seq::ZERO).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    assert!(handle.wait_idle().await.unwrap().is_some());
    selected.assert_finished();
    drop(handle);
    let events: Vec<_> = events.try_collect().await.unwrap();
    assert!(events.iter().any(|e| matches!(e,ClientEvent::Durable(e) if matches!(&e.event,
        Durable::InvocationStarted{role,provider,model,..} if role.as_str()=="secondary" && provider.as_str()=="alternate" && model.as_str()=="alternate-model"))));
    assert!(events.iter().any(|e| matches!(e,ClientEvent::Durable(e) if matches!(&e.event,
        Durable::ControlChanged{..}) && e.command.as_ref().is_some_and(|id|id.as_str()=="create-alt"))));
}

/// Runs only in the subprocess started by the crash test. The parent kills
/// this writer after its tool has made an observable durable filesystem change.
#[tokio::test]
async fn crash_writer_process() {
    let Some(root) = std::env::var_os("VERONA_TEST_CRASH_WRITER") else {
        return;
    };
    let f = Fixture::at(root.into());
    let request = Turn::new()
        .tool_call("done", "change", json!({"record":"completed"}))
        .tool_call("running", "change", json!({"record":"uncertain"}))
        .tool_call("later", "change", json!({"record":"never-started"}));
    let engine = f.builder(Script::new().turn(request)).build();
    let handle = engine
        .open(ClientCommand::new(
            "crash-fixture",
            Command::StartSession {
                cwd: None,
                controls: vec![Control::PermissionMode {
                    mode: PermissionMode::Bypass,
                }],
            },
        ))
        .await
        .unwrap();
    std::fs::write(f.root.join("session-id"), handle.id().to_string()).unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    panic!("writer unexpectedly finished");
}

#[tokio::test]
async fn killed_tool_writer_recovers_its_partial_round_without_repeating_any_effect() {
    use verona_model::operation::OperationState;
    use verona_testkit::scripted::Matcher;
    let fixture = Fixture::new();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_writer_process", "--nocapture"])
        .env("VERONA_TEST_CRASH_WRITER", &fixture.root)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !fixture.root.join("inside-tool").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "writer exited before reaching its tool"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("writer reached the filesystem effect");
    let id: SessionId = std::fs::read_to_string(fixture.root.join("session-id"))
        .unwrap()
        .parse()
        .unwrap();
    let resume = ClientCommand::new("restart/1", Command::ResumeSession { session: id });
    let engine = fixture
        .builder(
            Script::new().turn(
                Turn::new()
                    .expect(Matcher::tool_result("done"))
                    .expect(Matcher::tool_result("running"))
                    .expect(Matcher::tool_result("later"))
                    .expect(Matcher::contains_text("external outcome is unknown"))
                    .text("I will verify the earlier write."),
            ),
        )
        .build();
    assert!(
        engine.open(resume.clone()).await.is_err(),
        "a live writer retains ownership"
    );
    child.kill().await.unwrap();
    // Check a copy of what the writer left, so that the engine below still
    // finds the original (#536).
    store_crash::check_copy_of(fixture.root.join("data"), id).await;
    let handle = engine.open(resume.clone()).await.unwrap();
    let state = replayed(&handle).await;
    let ops: Vec<_> = state.operations.records().map(|op| op.state).collect();
    assert_eq!(ops.len(), 3);
    for expected in [
        OperationState::Completed,
        OperationState::Cancelled,
        OperationState::Unknown,
    ] {
        assert!(ops.contains(&expected), "{ops:?}");
    }
    let unknown = state.operations.outstanding().next().unwrap().id;
    let resumed_head = handle.reader().head().unwrap();
    drop(handle);
    let handle = engine.open(resume).await.unwrap();
    assert_eq!(
        handle.reader().head().unwrap(),
        resumed_head,
        "a second recovery appended no duplicates"
    );
    handle
        .submit(ClientCommand::new(
            "continue",
            Command::SendMessage {
                session: id,
                content: vec![InputPart::text("What happened?")],
            },
        ))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    assert_eq!(
        replayed(&handle)
            .await
            .operations
            .get(unknown)
            .unwrap()
            .state,
        OperationState::Unknown
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("effects")).unwrap(),
        "completed\nuncertain\n"
    );
    let events = handle.reader().subscribe(Seq::ZERO).await.unwrap();
    drop(handle);
    let events = events.try_collect::<Vec<_>>().await.unwrap();
    let unknown_receipts = events.iter().filter(|event| {
        let ClientEvent::Durable(row) = event else {
            return false;
        };
        matches!(&row.event, Durable::ToolCallFinished {
            operation, status: ToolCallStatus::Unknown, ..
        } if *operation == unknown)
    });
    assert_eq!(unknown_receipts.count(), 1);
}

#[tokio::test]
async fn file_change_waits_for_both_tool_results_before_the_next_invocation() {
    use verona_model::{entry::EntryBody, refs::ActorRef};
    use verona_prompt::notices::Notice;
    use verona_tools_fs::watch::FileChange;

    let f = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(
                Turn::new()
                    .tool_call("first", "change", json!({}))
                    .tool_call("second", "change", json!({})),
            )
            .turn(Turn::new().text("settled")),
    );
    let engine = f
        .builder_with_provider(provider.clone())
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    let mut questions = handle.approvals();
    handle.submit(message(&handle)).await.unwrap();
    let mut previous = None;
    let notice = Notice::FileChanged {
        path: "module.rs".into(),
        change: FileChange::Created,
    };
    for i in 0..2 {
        let question = tokio::time::timeout(
            Duration::from_secs(5),
            questions.wait_for(|pending| pending.iter().any(|q| Some(&q.id) != previous.as_ref())),
        )
        .await
        .unwrap()
        .unwrap()
        .iter()
        .find(|q| Some(&q.id) != previous.as_ref())
        .unwrap()
        .clone();
        if i == 0 {
            handle
                .submit(ClientCommand::new(
                    "during-tools",
                    Command::SendMessage {
                        session: handle.id(),
                        content: vec![InputPart::text("A user follow-up.")],
                    },
                ))
                .await
                .unwrap();
            std::fs::write(f.root.join("module.rs"), b"fn added() {}").unwrap();
            handle.notify(notice.clone()).await.unwrap();
        }
        let state = replayed(&handle).await;
        let queued = state
            .inbox
            .messages()
            .find(|m| m.received.from == ActorRef::Harness)
            .unwrap();
        assert_eq!(
            queued.presented_in,
            Vec::<verona_model::id::InvocationId>::new()
        );
        assert!(!state.context.head().unwrap().entries().iter().any(|e|
            matches!(&e.body, EntryBody::Content { content_ref, .. } if *content_ref == queued.received.content_ref)));
        previous = Some(question.id.clone());
        handle
            .submit(ClientCommand::new(
                format!("answer-{i}"),
                Command::AnswerApproval {
                    session: handle.id(),
                    approval: question.id.clone(),
                    answer: ApprovalAnswer::AllowOnce,
                },
            ))
            .await
            .unwrap();
    }
    handle.wait_idle().await.unwrap();
    let state = replayed(&handle).await;
    assert_presented_notice(&handle, &state, &provider, &notice);
}

#[track_caller]
fn assert_presented_notice(
    handle: &SessionHandle,
    state: &verona_model::state::SessionState,
    provider: &ScriptedProvider,
    notice: &verona_prompt::notices::Notice,
) {
    use verona_model::{
        entry::{EntryBody, Retention},
        refs::{ActorRef, SourceRef},
    };
    use verona_prompt::notices::{AUTHORITY_LABEL, notice_registry};
    let expected = notice
        .render(&notice_registry().expect("notice templates"))
        .expect("expected notice");
    let requests = provider.canonical_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].preamble, requests[1].preamble);
    let added = &requests[1].items[requests[0].items.len()..];
    let results: Vec<_> = added
        .iter()
        .flat_map(|i| i.item.tool_results().map(|r| r.call_id.as_str()))
        .collect();
    assert_eq!(results, ["first", "second"]);
    assert_eq!(
        added[added.len() - 2].item,
        verona_content::item::Item::text(verona_content::item::Role::User, "A user follow-up.",)
    );
    assert_eq!(added.last().expect("fixture notice").item, expected.item);
    assert_eq!(
        added
            .iter()
            .filter(|i| serde_json::to_string(&i.item)
                .expect("fixture notice")
                .contains(AUTHORITY_LABEL))
            .count(),
        1
    );
    let receipt = state
        .inbox
        .messages()
        .find(|m| m.received.from == ActorRef::Harness)
        .expect("fixture notice");
    assert_eq!(receipt.presented_in.len(), 1);
    let (entry, source) = state
        .context
        .head()
        .expect("fixture notice")
        .entries()
        .into_iter()
        .find_map(|entry| match &entry.body {
            EntryBody::Content {
                content_ref,
                source_refs,
                ..
            } if *content_ref == receipt.received.content_ref => {
                let [
                    SourceRef::Message { message_id },
                    SourceRef::Object { object },
                ] = source_refs.as_slice()
                else {
                    panic!("missing notice sources: {source_refs:?}")
                };
                assert_eq!(*message_id, receipt.received.message_id);
                Some((entry, *object))
            }
            _ => None,
        })
        .expect("fixture notice");
    assert_eq!(entry.base.retention, Retention::SESSION);
    let source: Value = serde_json::from_slice(
        &handle
            .reader()
            .object(source)
            .expect("fixture notice")
            .bytes,
    )
    .expect("fixture notice");
    assert_eq!(
        source["notice"],
        serde_json::to_value(notice).expect("fixture notice")
    );
    assert_eq!(
        source["template"],
        serde_json::to_value(expected.template).expect("fixture notice")
    );
    assert_eq!(
        source["dependencies"],
        serde_json::to_value(expected.dependencies).expect("fixture notice")
    );
}

#[tokio::test]
async fn attachments_and_idle_notices_replay_without_reading_the_original_file() {
    use verona_model::{entry::EntryBody, refs::SourceRef};
    use verona_prompt::{attachments::Attachment, notices::Notice};
    use verona_tools_fs::watch::FileChange;

    let f = Fixture::new();
    let engine = f
        .builder(Script::new().turn(Turn::new().text("read")))
        .build();
    let handle = engine.open(start()).await.unwrap();
    let path = f.root.join("readme");
    std::fs::write(&path, "original bytes").unwrap();
    let input = ClientCommand::new(
        "attached",
        Command::SendMessage {
            session: handle.id(),
            content: vec![InputPart::Attachment {
                reference: "readme".into(),
            }],
        },
    );
    handle.submit(input.clone()).await.unwrap();
    handle.wait_idle().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let notice = Notice::FileChanged {
        path: "readme".into(),
        change: FileChange::Removed,
    };
    handle.notify(notice).await.unwrap();
    assert_eq!(replayed(&handle).await.invocations.records().count(), 1);
    drop(handle);
    drop(engine);
    let provider = ScriptedProvider::new(Script::new().turn(Turn::new().text("continued")));
    let engine = f.builder_with_provider(provider.clone()).build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(input).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    let requests = provider.canonical_requests();
    assert_eq!(requests.len(), 1);
    let text = serde_json::to_string(&requests[0].items).unwrap();
    assert!(text.find("original bytes").unwrap() < text.find("was removed").unwrap());
    assert!(text.find("was removed").unwrap() < text.find("Hello.").unwrap());
    let state = replayed(&handle).await;
    let attachment = state
        .context
        .head()
        .unwrap()
        .entries()
        .into_iter()
        .find_map(|e| {
            let EntryBody::Content { source_refs, .. } = &e.body else {
                return None;
            };
            source_refs.iter().find_map(|source| match source {
                SourceRef::Object { object } => serde_json::from_slice::<Attachment>(
                    &handle.reader().object(*object).unwrap().bytes,
                )
                .ok(),
                _ => None,
            })
        })
        .unwrap();
    assert_eq!(
        attachment.source_digest.unwrap(),
        verona_types::Blake3Digest::of(b"original bytes")
    );
    assert_eq!(attachment.mention, "readme".parse().unwrap());
}

/// The error that a client gets when it subscribes to `session` and when it
/// resumes it, which must be the same.
async fn refused(engine: &verona_core::api::Engine, session: SessionId) -> (ErrorKind, String) {
    use verona_protocol::wire::{Subscribe, WireEngine};

    let request = Subscribe {
        session,
        after: Seq::ZERO,
    };
    let subscribed = engine.subscribe(request, false).await.err();
    let subscribed = subscribed.expect("the subscription is refused");
    let resume = ClientCommand::new("resume", Command::ResumeSession { session });
    let resumed = engine.open(resume).await.expect_err("refused").error;
    assert_eq!(subscribed, resumed);
    (resumed.kind, resumed.message)
}

#[tokio::test]
async fn a_client_can_tell_an_unfinished_session_from_a_damaged_one() {
    use verona_model::event::EventKind;
    use verona_protocol::wire::{Subscribe, WireEngine};
    use verona_store::journal::{Journal, NewEvent, SqliteJournal};
    use verona_types::time::Timestamp;

    let f = Fixture::new();
    let engine = f.builder(Script::new()).build();
    let store = ProjectStore::open(f.root.join("data"), Arc::new(ModelIndexer)).unwrap();

    // A killed process leaves an empty file, or one that has only the tables.
    let [empty, tables, damaged] = std::array::from_fn(|_| SystemIdGen.next_id::<SessionId>());
    std::fs::write(store.session_path(&empty), "").unwrap();
    drop(SqliteJournal::open(&store.session_path(&tables)).unwrap());
    for session in [empty, tables] {
        let expected = format!("session {session} has no events");
        assert_eq!(
            refused(&engine, session).await,
            (ErrorKind::UnknownSession, expected)
        );
    }
    assert_eq!(std::fs::read(store.session_path(&empty)).unwrap(), b"");

    std::fs::write(store.session_path(&damaged), "not a database").unwrap();
    let (kind, message) = refused(&engine, damaged).await;
    assert_eq!(kind, ErrorKind::Storage);
    assert!(
        message.starts_with(&format!("reading session {damaged}: ")),
        "{message}"
    );

    // The system refuses to open a socket, for root too, and cannot say what
    // is behind a link to itself.
    #[cfg(unix)]
    {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let sockets = tempfile::tempdir().unwrap();
        let socket = sockets.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let [refusing, looping] = std::array::from_fn(|_| SystemIdGen.next_id::<SessionId>());
        symlink(&socket, store.session_path(&refusing)).unwrap();
        let link = store.session_path(&looping);
        symlink(&link, &link).unwrap();
        for (session, reason) in [
            (refusing, "unable to open database file"),
            (looping, "cannot check whether the session's file exists: "),
        ] {
            let (kind, message) = refused(&engine, session).await;
            assert_eq!(kind, ErrorKind::Storage, "{message}");
            assert!(
                message.starts_with(&format!("reading session {session}: ")),
                "{message}"
            );
            assert!(message.contains(reason), "{message}");
            assert!(!message.contains('/'), "{message}");
        }
    }

    // If one event is damaged, the subscription opens and its feed fails.
    let session = SystemIdGen.next_id::<SessionId>();
    let event = NewEvent {
        id: SystemIdGen.next_id(),
        kind: EventKind::SessionCreated,
        schema_version: 1,
        recorded_at: Timestamp::from_millis(1),
        payload: b"not an event".to_vec(),
    };
    store.append(&session, Seq::ZERO, &[event]).unwrap();
    let request = Subscribe {
        session,
        after: Seq::ZERO,
    };
    let subscription = engine.subscribe(request, false).await.expect("opens");
    let read = subscription.feed.try_collect::<Vec<_>>().await;
    let error = read.expect_err("the feed fails");
    assert_eq!(error.kind, ErrorKind::Storage);
    assert!(
        error
            .message
            .starts_with(&format!("reading session {session}: ")),
        "{}",
        error.message
    );
}

#[path = "engine_api/child_tools.rs"]
mod child_tools;
#[path = "engine_api/children.rs"]
mod children;

#[path = "engine_api/anthropic_faults.rs"]
mod anthropic_faults;
#[path = "engine_api/archive.rs"]
mod archive;

#[path = "engine_api/bundle.rs"]
mod bundle;
#[path = "engine_api/command_order.rs"]
mod command_order;
#[path = "engine_api/commands.rs"]
mod commands;
#[path = "engine_api/cooldown.rs"]
mod cooldown;
#[path = "manuals/omitting.rs"]
mod omitting;
#[path = "engine_api/proposals.rs"]
mod proposals;

#[cfg(unix)]
#[path = "engine_api/reader.rs"]
mod reader;
#[cfg(unix)]
#[path = "engine_api/resources.rs"]
mod resources;
#[path = "engine_api/scoped_skills.rs"]
mod scoped_skills;
#[path = "engine_api/store_crash.rs"]
mod store_crash;
