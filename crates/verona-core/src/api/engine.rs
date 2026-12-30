//! Project engine, session command dispatch and the active writer (#116, #631, #693, #793, #1283, #1287, #1294, #1328, #1329, #1490, #1596).

pub(crate) mod blocking;
mod child_tools;
mod children;
mod client_tools;
mod order;
mod preamble;
#[cfg(test)]
mod stop_tests;
mod wire;
pub use children::{ChildLimits, ChildResult, ChildRole, ChildSession, ChildStatus};
pub(crate) use children::{
    apply_child_profile, child_permission_ceiling, child_policy, recorded_child_ceiling,
};
pub use preamble::NewSession;

use super::{SessionReader, approvals::Approvals};
use crate::inputs::Incoming;
use crate::{
    controls::with_model_id,
    interrupt::{Steering, SteeringError},
    r#loop::{AgentLoop, LoopError, LoopSetup, RunOutcome, Starting},
    prepare::{RequestPreamble, commands::CommandPreview},
    roles::{RoleError, RoleProviders},
    scheduler::SchedulerConfig,
    session::{EventDraft, Session, SessionEnv},
    structured::OutputContract,
};
use client_tools::ClientTools;
use futures::FutureExt;
use order::Place;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{oneshot, watch};
use verona_catalog::model::Catalog;
use verona_commands::command::typed::{CommandCaller, CommandPlacement};
use verona_config::{load::Config, lock::FileLock};
use verona_context::{archive::ArchiveTools, tool_search};
use verona_exec::env::Environment;
use verona_model::{
    apply::Payload,
    id::{IdGen, Seq, SessionId, SystemIdGen},
    refs::ActorRef,
    session::{RecordedWorkingDirectory, SessionCreated, SessionProjectAssigned, SessionResumed},
};
use verona_permissions::approval::{ApprovalFlow, ApprovalRequest};
use verona_prompt::notices::Notice;
use verona_protocol::{
    command::{ClientCommand, ClientCommandId, Command, Control},
    event::{ErrorInfo, ErrorKind, Rejection},
};
use verona_store::{
    journal::{Journal, SqliteJournal},
    layout::ProjectStore,
    projections::{ProjectionError, open_if_created, session_creation},
    schema::StoreOptions,
    sessions::SessionLease,
};
use verona_telemetry::export::{Exporter, Writer};
use verona_tools::registry::ToolOrigin;
use verona_types::{BuiltinTool, error::ErrorChain, resource::ResourceName};

type CommandResult = Result<(), ErrorInfo>;

/// Why a turn failed.
#[derive(Debug, Clone)]
struct TurnError {
    /// The whole error, for a caller in the process.
    info: ErrorInfo,
    /// The error as the session's clients get it (#1440).
    client: ErrorInfo,
    /// Whether the session lost something, so that a stop has to report it: its
    /// store failed, or its writer is gone. Any other error concerns only the
    /// turn, and its clients know about it.
    broken: bool,
}

impl TurnError {
    /// The error `info`, which the loop did not return. Clients read `message`.
    fn broken(info: ErrorInfo, message: &str) -> Self {
        Self {
            client: ErrorInfo::new(info.kind, message),
            info,
            broken: true,
        }
    }
}

/// Saves what a child's turn returned for its parent. It gives the result of
/// the turn, and tells the clients if only the saving failed. The loop has told
/// them about its own error.
fn finish_turn(
    agent: &mut AgentLoop,
    result: Result<RunOutcome, LoopError>,
) -> Result<Option<RunOutcome>, TurnError> {
    let (reply, result) = match result {
        Ok(outcome) => (Ok(Some(outcome.clone())), Ok(Some(outcome))),
        Err(error) => {
            let client = agent.client_error(&error);
            let broken = error.kind() == ErrorKind::Storage;
            let unserved = if let LoopError::Role(error) = &error {
                agent.providers.why_unserved(&agent.session, error)
            } else {
                None
            };
            // The model of the parent gets the error's own message. A caller in
            // the process also gets the reason for each provider (#1458).
            let reply = run_error(error);
            let mut info = reply.clone();
            if let Some(unserved) = unserved {
                info.message = unserved.to_string();
            }
            let error = TurnError {
                info,
                client,
                broken,
            };
            (Err(reply), Err(error))
        }
    };
    if let Err(info) = children::finish_turn(agent.session_mut(), &reply) {
        let error = TurnError::broken(info, "could not save the child's result");
        if result.is_ok() {
            agent.report(error.client.clone());
        }
        return Err(error);
    }
    result
}

fn storage(error: impl std::error::Error) -> ErrorInfo {
    ErrorInfo::new(ErrorKind::Storage, ErrorChain::new(&error).to_string())
}
/// A failure to read a session's file. This adds the session's ID to the cause
/// and not the file's path, because a client sees the message.
fn unreadable(session: SessionId, error: &impl std::error::Error) -> ErrorInfo {
    ErrorInfo::new(
        ErrorKind::Storage,
        format!("reading session {session}: {}", ErrorChain::new(error)),
    )
}
fn run_error(error: LoopError) -> ErrorInfo {
    match error {
        LoopError::Invocation { reason, .. } => crate::stream::failure_info(&reason),
        other => ErrorInfo::new(other.kind(), ErrorChain::new(&other).to_string()),
    }
}

fn invalid(message: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new(ErrorKind::InvalidCommand, message)
}
/// Waits until the phase of the session's writer changes.
async fn phase_change(phase: &mut watch::Receiver<RunState>) -> Result<(), ErrorInfo> {
    #[expect(
        clippy::map_err_ignore,
        reason = "a watch fails only when its sender is gone, which the message says"
    )]
    phase.changed().await.map_err(|_| invalid("writer closed"))
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Configures one project's engine. The setup supplies its default adapter,
/// credentials, tool registry, system preamble and execution environment.
#[derive(Debug, Clone)]
pub struct EngineBuilder {
    commands: Arc<verona_commands::registry::Registry>,
    hooks: verona_hooks::Registry,
    child_limits: ChildLimits,
    child_profiles:
        Option<BTreeMap<verona_commands::agent::AgentName, verona_commands::agent::Agent>>,
    preambles: Option<preamble::Preambles>,
    store: Arc<ProjectStore>,
    project: SessionProjectAssigned,
    setup: LoopSetup,
    config: Option<Config>,
    permissions: SchedulerConfig,
    telemetry: Option<Exporter>,
    roles: Option<RoleProviders>,
    interactive: bool,
    archive: bool,
    output_contract: Option<OutputContract>,
}

impl EngineBuilder {
    /// One project store and the recorded identity and working directory
    /// that its session commands use.
    ///
    /// Each new session starts with a copy of `setup`, and so does each child.
    /// Give it the full preamble even if the engine only resumes a session,
    /// which replays the one it recorded (#1282). [`Self::preambles`] gives each
    /// new session a preamble for its own model instead.
    #[must_use]
    pub fn new(
        store: Arc<ProjectStore>,
        project: SessionProjectAssigned,
        setup: LoopSetup,
    ) -> Self {
        Self {
            store,
            commands: Arc::new(verona_commands::registry::Registry::new()),
            hooks: verona_hooks::Registry::default(),
            project,
            setup,
            config: None,
            permissions: SchedulerConfig::default(),
            telemetry: None,
            roles: None,
            interactive: false,
            archive: false,
            output_contract: None,
            child_limits: ChildLimits::default(),
            child_profiles: None,
            preambles: None,
        }
    }

    /// Supplies the named local command templates accepted by session clients.
    #[must_use]
    pub fn with_commands(mut self, commands: verona_commands::registry::Registry) -> Self {
        self.commands = Arc::new(commands);
        self
    }

    /// Install current host-authorized handlers before accepting input.
    /// Reopening a session only observes new events. Handler registrations
    /// are never restored from a journal or frozen configuration.
    #[must_use]
    pub fn with_hooks(mut self, hooks: verona_hooks::Registry) -> Self {
        self.hooks = hooks;
        self
    }

    /// Makes read-only archive search and load available in new sessions.
    /// Reopened sessions retain their frozen tool definitions. Reads are
    /// restricted to the engine project and the active session.
    #[must_use]
    pub const fn with_archive_tools(mut self) -> Self {
        self.archive = true;
        self
    }

    /// Enables model-facing child spawn, send and wait tools. The first supplied profile
    /// with a given name wins, matching project-first agent discovery order.
    #[must_use]
    pub fn with_child_tools(
        mut self,
        agents: impl IntoIterator<Item = verona_commands::agent::Agent>,
    ) -> Self {
        let mut profiles = BTreeMap::new();
        for agent in agents {
            profiles.entry(agent.name.clone()).or_insert(agent);
        }
        self.child_profiles = Some(profiles);
        self
    }

    /// Builds the preamble of each new session, children included, for the model
    /// that it starts on. The controls of its start command, or the role and
    /// the pins of a child, can choose another model than the one of the setup.
    /// Without this, the session gets the preamble of the setup, whatever its
    /// model (#1294, #1329).
    ///
    /// The engine calls `build` once for each session that has not recorded a
    /// preamble, and adds what it adds to the setup's preamble. The session
    /// keeps the result, also when a later control changes its model. During an
    /// outage, the model is the fallback that can serve the session, or without
    /// one the model that serves it after the outage. A session that no provider
    /// can serve at all gets the preamble of the setup. Return equal preambles
    /// for sessions on one model with the same [`NewSession::tools`], so that
    /// they share a cached prefix. If the setup has scope tools, call
    /// [`RequestPreamble::declare_scope_tools`].
    ///
    /// The preamble can defer a tool that a child is limited to. The child loads
    /// it with `tool_search` and `call_tool`, which reach no tool outside its
    /// limit (#1330). Defer nothing if [`NewSession::loads_deferred_tools`] is
    /// false, because the child would lose the tool (#1328).
    ///
    /// `build` runs on a blocking thread. Its error is the reason that the
    /// session could not start.
    #[must_use]
    pub fn preambles(
        mut self,
        build: impl Fn(NewSession<'_>) -> Result<RequestPreamble, ErrorInfo> + Send + Sync + 'static,
    ) -> Self {
        self.preambles = Some(preamble::Preambles(Arc::new(build)));
        self
    }

    /// Constrains the maximum child depth and the total children per parent.
    #[must_use]
    pub const fn child_limits(mut self, limits: ChildLimits) -> Self {
        self.child_limits = limits;
        self
    }

    /// Freezes effective ambient configuration when a new session starts.
    #[must_use]
    pub fn config(mut self, config: Config) -> Self {
        self.config = Some(config);
        self
    }

    /// Registers the callable provider transports, credentials and catalog
    /// used to resolve each invocation's selected role.
    #[must_use]
    pub fn roles(mut self, providers: RoleProviders) -> Self {
        self.roles = Some(providers);
        self
    }

    /// Requires a validated JSON value at the end of each turn of a new root
    /// session. A child answers its parent, so neither it nor its children get
    /// the contract. A resumed session keeps what it recorded (#1292).
    ///
    /// By contrast, a contract in the [`LoopConfig`](crate::loop::LoopConfig)
    /// of the setup applies to every new session, children included.
    #[must_use]
    pub fn output_contract(mut self, contract: Option<OutputContract>) -> Self {
        self.output_contract = contract;
        self
    }

    /// Sets permission rules, limits and how long approvals may wait.
    #[must_use]
    pub fn permissions(mut self, config: SchedulerConfig) -> Self {
        self.permissions = config;
        self
    }

    /// Export metadata for future commits on attached session writers.
    /// Disabled by default. Replay and offline inspection never export traces.
    #[must_use]
    pub fn telemetry(mut self, exporter: Option<Exporter>) -> Self {
        self.telemetry = exporter;
        self
    }

    /// Routes permission questions to the session handle's approval stream.
    /// When the timeout of [`SchedulerConfig::approvals`] passes, the engine
    /// withdraws the unanswered question and denies the call.
    #[must_use]
    pub const fn interactive_approvals(mut self) -> Self {
        self.interactive = true;
        self
    }

    /// Starts accepting commands. Sessions are opened on demand.
    #[must_use]
    pub fn build(self) -> Engine {
        Engine {
            builder: Arc::new(self),
            sessions: Arc::default(),
            opening: Arc::default(),
            stopping: Arc::default(),
        }
    }

    /// Builds an engine to use from now on in place of `previous`, which must
    /// be for the same project (#1283).
    ///
    /// The two engines share their active sessions. A session that is active
    /// in `previous` keeps its setup, and so do the children that it starts.
    /// This engine returns the handle of such a session instead of opening the
    /// session again. [`Engine::suspend`] on either one stops both.
    ///
    /// This engine also uses the [`telemetry`](Self::telemetry) exporter of
    /// `previous`, if it has one. The last session of `previous` would
    /// otherwise shut its exporter down, which can wait for the collector.
    ///
    /// Call this on a blocking thread, because it can close the exporter that
    /// this builder does not use.
    #[must_use]
    pub fn build_replacing(mut self, previous: &Engine) -> Engine {
        if let Some(exporter) = &previous.builder.telemetry {
            self.telemetry = Some(exporter.clone());
        }
        Engine {
            builder: Arc::new(self),
            sessions: Arc::clone(&previous.sessions),
            opening: Arc::clone(&previous.opening),
            stopping: Arc::clone(&previous.stopping),
        }
    }
}

/// The entry point for a project's sessions. Commands return the submitting
/// client's rejection directly. Accepted commands have receipts in the journal.
#[derive(Debug, Clone)]
pub struct Engine {
    builder: Arc<EngineBuilder>,
    // Held only briefly, also by async callers.
    sessions: Arc<Mutex<BTreeMap<SessionId, Weak<Active>>>>,
    // Runs opens one at a time. Their blocking part holds it on a blocking
    // thread, so a caller waiting for it does not hold a runtime worker.
    opening: Arc<tokio::sync::Mutex<()>>,
    stopping: Arc<AtomicBool>,
}

impl Engine {
    /// The names of the tools that an engine can add to a session, beyond the
    /// tools that the host registers in its [`LoopSetup`]. A host that turns a
    /// deny-list into a list of allowed tools needs both, or it also denies
    /// these (#1328).
    ///
    /// Debug builds check this list each time a session starts.
    pub const TOOLS: [&'static str; 9] = [
        BuiltinTool::ChildSpawn.name(),
        BuiltinTool::ChildSend.name(),
        BuiltinTool::ChildWait.name(),
        ArchiveTools::NAMES[0],
        ArchiveTools::NAMES[1],
        BuiltinTool::ReadSpill.name(),
        BuiltinTool::LoadSkill.name(),
        tool_search::NAMES[0],
        tool_search::NAMES[1],
    ];

    /// Creates or resumes a session, returning a handle to its single writer.
    /// A repeated start command returns its original session, even after the
    /// engine is restarted. Use `SessionHandle::submit` for other commands.
    ///
    /// The open waits for other processes that are starting a session in
    /// this project, searches the journals for a repeated start, and replays
    /// and recovers the session. That work runs on a blocking thread, under
    /// the caller's tracing subscriber and span, so a slow open does not hold
    /// a runtime worker. Opens on one engine run one at a time. If the
    /// caller stops waiting, the open still finishes, and a retried command
    /// finds its session.
    ///
    /// # Errors
    ///
    /// Returns a correlated rejection if the command is invalid, the session
    /// is sealed, missing or owned by another writer, or its journal or
    /// configuration cannot be used.
    #[expect(
        clippy::same_name_method,
        reason = "the in-process API; the WireEngine impl in engine/wire.rs forwards to it"
    )]
    pub async fn open(&self, command: ClientCommand) -> Result<SessionHandle, Rejection> {
        self.open_with(command, None).await
    }

    async fn open_with(
        &self,
        command: ClientCommand,
        client: Option<ClientTools>,
    ) -> Result<SessionHandle, Rejection> {
        let (id, session) = (command.id.clone(), command.command.session());
        self.offload(move |engine| engine.open_inner(&command, client.as_ref()))
            .await
            .map_err(|error| Rejection::new(id, session, error))
    }

    /// Runs the blocking part of an open on a blocking thread. It holds the
    /// open gate until it ends, even if the caller stops waiting. The new
    /// session's span sees a subscriber the caller scoped to the open.
    async fn offload<T: Send + 'static>(
        &self,
        open: impl FnOnce(&Self) -> Result<T, ErrorInfo> + Send + 'static,
    ) -> Result<T, ErrorInfo> {
        let gate = Arc::clone(&self.opening).lock_owned().await;
        let engine = self.clone();
        blocking::run("the session open", move || {
            let _gate = gate;
            open(&engine)
        })
        .await?
    }

    /// Stops accepting work and interrupts all active turns, including children.
    /// Waits for their writers to finish recording the outcome. The durable
    /// sessions remain resumable by a new engine.
    ///
    /// # Errors
    ///
    /// Returns an error if a writer cannot commit the interrupt or finish its
    /// turn. An error of the turn itself, such as a failed model request, is
    /// not such an error, because the session's events report it.
    pub async fn suspend(&self) -> Result<(), ErrorInfo> {
        let handles: Vec<_> = {
            // An open in progress finishes first. Its session is then among
            // these handles, and later opens see the stop.
            let _opening = self.opening.lock().await;
            let sessions = lock(&self.sessions);
            self.stopping.store(true, Ordering::Release);
            sessions
                .values()
                .filter_map(Weak::upgrade)
                .map(|inner| SessionHandle { inner })
                .collect()
        };
        let results = futures::future::join_all(handles.iter().map(SessionHandle::suspend)).await;
        results.into_iter().collect()
    }

    fn ensure_running(&self) -> Result<(), ErrorInfo> {
        if self.stopping.load(Ordering::Acquire) {
            Err(invalid("the host is stopping"))
        } else {
            Ok(())
        }
    }

    /// The handle of a session that has its writer open in this engine.
    #[must_use]
    pub fn active(&self, id: SessionId) -> Option<SessionHandle> {
        lock(&self.sessions)
            .get(&id)
            .and_then(Weak::upgrade)
            .map(|inner| SessionHandle { inner })
    }

    /// The blocking part of an open. The caller holds the open gate.
    #[expect(
        clippy::disallowed_methods,
        reason = "Engine::open runs this on the blocking pool, and assert_blocking_allowed checks it"
    )]
    fn open_inner(
        &self,
        command: &ClientCommand,
        client: Option<&ClientTools>,
    ) -> Result<SessionHandle, ErrorInfo> {
        super::assert_blocking_allowed();
        self.ensure_running()?;
        let store = &self.builder.store;
        let env = SessionEnv::for_project(store);
        let id = match &command.command {
            Command::StartSession { .. } => {
                // Protect lookup + creation across engines using this project.
                // The catalog is a recoverable projection, so scan journal IDs.
                // Waiting for another process's start is why opens block.
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(store.dir().join("session-start.lock"))
                    .map_err(storage)?;
                file.lock().map_err(storage)?;
                let _start = FileLock::new(file);
                let mut existing = None;
                for session in store.session_ids().map_err(storage)? {
                    let unreadable = |error: ProjectionError| unreadable(session, &error);
                    let path = store.session_path(&session);
                    let Some(db) =
                        open_if_created(&path, &StoreOptions::default()).map_err(unreadable)?
                    else {
                        continue;
                    };
                    let row = session_creation(&db, &session).map_err(unreadable)?;
                    if row
                        .map(|r| r.to_raw())
                        .transpose()
                        .map_err(storage)?
                        .as_ref()
                        .and_then(super::transcript::client_id)
                        .as_ref()
                        == Some(&command.id)
                    {
                        existing = Some(session);
                        break;
                    }
                }
                if let Some(id) = existing {
                    id
                } else {
                    let (agent, lease) = self.create(&env, command, None, client)?;
                    return Ok(self.attach(agent, lease));
                }
            }
            Command::ResumeSession { session } => *session,
            _ => return Err(invalid("expected start_session or resume_session")),
        };
        if let Some(handle) = self.active(id) {
            if client.is_some() {
                return Err(invalid("cannot replace client tools on an active session"));
            }
            if matches!(command.command, Command::ResumeSession { .. }) {
                handle.resume(&command.id)?;
            }
            return Ok(handle);
        }
        let head = env.journal.head(&id).map_err(|e| unreadable(id, &e))?;
        if head == Seq::ZERO {
            return Err(ErrorInfo::new(
                ErrorKind::UnknownSession,
                format!("session {id} has no events"),
            ));
        }
        // Take ownership before replay or any startup/resume append. A busy
        // lease is an ordinary command rejection and leaves the owner intact.
        let lease = self.lease(id)?;
        let mut session = Session::open(env, id).map_err(|e| match e {
            crate::session::SessionError::NotFound(_) => {
                ErrorInfo::new(ErrorKind::UnknownSession, e.to_string())
            }
            other => unreadable(id, &other),
        })?;
        if session.state().session.is_sealed() {
            return Err(invalid("the session is sealed"));
        }
        client_tools::validate_epoch(&session, client)?;
        let resume = matches!(command.command, Command::ResumeSession { .. })
            && !Receipts::contains(&Mutex::default(), &session.reader(), &command.id)?;
        // Only the new owner of the on-disk lease may declare another
        // writer's work interrupted. Reconnecting clients never do this.
        crate::recovery::reconcile(&mut session).map_err(run_error)?;
        let mut agent = self.start(session, client, None)?;
        if resume {
            record_resume(agent.session_mut(), &command.id)?;
        }
        Ok(self.attach(agent, lease))
    }

    fn lease(&self, id: SessionId) -> Result<SessionLease, ErrorInfo> {
        self.builder.store.try_session_writer(id).map_err(|error| {
            use verona_store::sessions::SessionError;
            match error {
                SessionError::ActiveWriter(_) => invalid(error.to_string()),
                SessionError::NotFound(_)
                | SessionError::Lease(_)
                | SessionError::Object(_)
                | SessionError::Journal(_)
                | SessionError::Projection(_) => storage(error),
            }
        })
    }

    fn create(
        &self,
        env: &SessionEnv,
        command: &ClientCommand,
        child: Option<&children::Reservation>,
        client: Option<&ClientTools>,
    ) -> Result<(AgentLoop, SessionLease), ErrorInfo> {
        let Command::StartSession { cwd, controls } = &command.command else {
            return Err(invalid("expected start_session"));
        };
        let controls = self.starting_controls(controls)?;
        let project = self.builder.project.clone();
        if let Some(cwd) = cwd {
            // The execution environment is configured for this one project.
            let configured = project.working_directory.as_ref();
            if configured.and_then(RecordedWorkingDirectory::path).as_ref() != Some(cwd) {
                return Err(invalid(
                    "requested cwd does not match the configured execution workspace",
                ));
            }
        }
        // Configure and validate against a private journal first. Publishing
        // a single append prevents a partially initialized session on failure.
        let staging = Arc::new(SqliteJournal::open_in_memory().map_err(storage)?);
        let mut staged = env.clone();
        staged.journal = Arc::<SqliteJournal>::clone(&staging);
        let id = child.map_or_else(
            || SessionId::from_uuid(env.ids.next_uuid()),
            |r| r.task.sent.target_session_id,
        );
        let lease = self.lease(id)?;
        let mut session = Session::empty(staged, id);
        let initialize = |session: &mut Session| -> CommandResult {
            let mut startup = vec![EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::SessionCreated(SessionCreated {}),
            )];
            if let Some(child) = child {
                startup[0].caused_by.push(child.parent.cause);
                startup.push(
                    EventDraft::new(
                        session.next_id(),
                        ActorRef::Harness,
                        Payload::SessionChildOf(child.parent),
                    )
                    .caused_by(child.parent.cause),
                );
            }
            startup.push(EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::SessionProjectAssigned(project),
            ));
            session.commit(startup).map_err(storage)?;
            for control in controls {
                session.set_control(control).map_err(storage)?;
            }
            Ok(())
        };
        if child.is_some() {
            initialize(&mut session)?;
        } else {
            session.with_command(&command.id, initialize)?;
        }
        if let Some(child) = child {
            children::receive(&mut session, &child.task)?;
        }
        let mut agent = self.start(session, client, child.map(|child| &child.initial))?;
        if let Some(child) = child {
            let session = agent.session_mut();
            session
                .inherit_child_settings(
                    child.initial.parent_mode,
                    child.initial.allowance,
                    child.parent.cause,
                )
                .map_err(storage)?;
            if let Some(role) = &child.initial.selection {
                session
                    .inherit_child_role(role, &child.initial.overrides, child.parent.cause)
                    .map_err(storage)?;
            }
        }
        let rows = staging.read_events(&id, Seq::ZERO).map_err(storage)?;
        env.journal
            .append_events(&id, Seq::ZERO, &rows)
            .map_err(storage)?;
        agent.session_mut().set_journal(Arc::clone(&env.journal));
        Ok((agent, lease))
    }

    /// The controls of a start command as the session records them. The session
    /// has no catalog yet, so this uses the one that it is about to record.
    fn starting_controls(&self, controls: &[Control]) -> Result<Vec<Control>, ErrorInfo> {
        let mut controls = controls.to_vec();
        if controls
            .iter()
            .any(|control| matches!(control, Control::ModelOverride { .. }))
        {
            let catalog = match &self.builder.roles {
                Some(providers) => Arc::clone(&providers.catalog),
                // As in `Starting::configured`.
                None => Arc::new(
                    verona_catalog::snapshot::bundled()
                        .map_err(|error| run_error(RoleError::from(error).into()))?,
                ),
            };
            controls = controls
                .into_iter()
                .map(|control| with_model_id(control, &catalog))
                .collect();
        }
        Ok(controls)
    }

    fn start(
        &self,
        mut session: Session,
        client: Option<&ClientTools>,
        new_child: Option<&children::InitialTask>,
    ) -> Result<AgentLoop, ErrorInfo> {
        if self.builder.archive {
            session.archive = Some(ArchiveTools::new(
                Arc::clone(&self.builder.store),
                self.builder.project.project_id.clone(),
                session.id(),
            ));
        }
        let mut setup = self.builder.setup.clone();
        if let Some(client) = client {
            setup.tools = Arc::clone(&client.tools);
        }
        if let Some(contract) = &self.builder.output_contract
            && session.state().session.parent.is_none()
        {
            setup.config.output_contract = Some(contract.clone());
        }
        let config = self.builder.config.as_ref();
        let starting = if let Some(providers) = &self.builder.roles {
            Starting::with_providers(session, &setup, config, providers.clone())
        } else {
            Starting::configured(session, &setup, config)
        }
        .map_err(run_error)?;
        if let Some(build) = &self.builder.preambles
            && starting.session.epoch().is_none()
            && let Some(preamble) = build.for_session(&starting, new_child)?
        {
            setup.preamble = preamble;
        }
        if let Some(client) = client {
            client.declare(&mut setup.preamble);
        }
        let host = Arc::clone(&setup.tools);
        if self.builder.child_profiles.is_some() {
            child_tools::install(self, &starting.session, &mut setup)?;
        }
        let mut agent = starting.start(setup).map_err(run_error)?;
        for entry in agent.setup.tools.iter() {
            let tool = entry.name();
            debug_assert!(
                host.contains(tool)
                    || (matches!(entry.origin(), ToolOrigin::Builtin)
                        && BuiltinTool::from_name(tool).is_some()
                        && Self::TOOLS.contains(&tool)),
                "the engine added {tool}, so register it as a built-in and list it in Engine::TOOLS"
            );
        }
        if !self.builder.hooks.is_empty() {
            agent
                .stage_hooks(self.builder.hooks.clone())
                .map_err(run_error)?;
        }
        Ok(agent)
    }

    fn attach(&self, agent: AgentLoop, lease: SessionLease) -> SessionHandle {
        // On unwind, drop the agent before the lease parameter.
        let mut agent = agent;
        // From here on, the writer commits only on blocking threads.
        agent.session_mut().off_workers = true;
        agent.family.directory = Some(self.builder.store.dir().to_path_buf());
        let approvals = Arc::new(Approvals::default());
        let mut scheduler = self.builder.permissions.clone();
        if self.builder.interactive {
            scheduler.approvals = ApprovalFlow::interactive(
                *scheduler.approvals.config(),
                Arc::<Approvals>::clone(&approvals),
            );
        }
        agent.set_scheduler(scheduler);
        if let Some(mut trace) = Writer::for_session(
            self.builder.telemetry.as_ref(),
            agent.session().id(),
            agent.setup.tools.names(),
        ) {
            let state = agent.session().state();
            if let Ok(stack) = state.context.stack() {
                for frame in stack.frames() {
                    if let Some(attempt) = state.attempts.get(frame.attempt_id) {
                        trace.resume(attempt);
                    }
                }
            }
            agent.session_mut().trace = Some(Box::new(trace));
        }
        let reader = agent.session().reader();
        let inner = Arc::new(Active {
            stopping: Arc::clone(&self.stopping),
            commands: Arc::clone(&self.builder.commands),
            environment: agent
                .setup
                .environment
                .as_ref()
                .and_then(|h| h.downcast_ref::<Arc<dyn Environment>>())
                .cloned(),
            questions: Arc::clone(&agent.questions),
            catalog: SessionCatalog(Arc::clone(&agent.providers.catalog)),
            writer: tokio::sync::Mutex::new(Some(agent)),
            reader,
            approvals,
            phase: watch::channel(RunState::Idle(Ok(None))).0,
            submissions: Arc::default(),
            line: Arc::default(),
            received: Mutex::default(),
            _lease: lease,
        });
        let mut sessions = lock(&self.sessions);
        sessions.retain(|_, weak| weak.strong_count() != 0);
        sessions.insert(inner.reader.id(), Arc::downgrade(&inner));
        SessionHandle { inner }
    }
}

fn record_resume(session: &mut Session, id: &ClientCommandId) -> CommandResult {
    session
        .with_command(id, |s| {
            s.commit(vec![EventDraft::new(
                s.next_id(),
                ActorRef::Harness,
                Payload::SessionResumed(SessionResumed {}),
            )])
        })
        .map(|_| ())
        .map_err(storage)
}

/// Only scan the tail since the last command. Receipts survive a new engine
/// because the index can always be reconstructed from journal envelopes.
#[derive(Debug, Default)]
struct Receipts {
    through: Seq,
    commands: BTreeSet<ClientCommandId>,
}

impl Receipts {
    /// Blocks while it reads the journal. It does not hold `seen` for that
    /// time, because async callers lock it too. Two scans can overlap. Each
    /// adds every command from the position it found to the head it read, so
    /// `seen` never misses one before `through`.
    fn contains(
        seen: &Mutex<Self>,
        reader: &SessionReader,
        id: &ClientCommandId,
    ) -> Result<bool, ErrorInfo> {
        let after = {
            let seen = lock(seen);
            if seen.commands.contains(id) {
                return Ok(true);
            }
            seen.through
        };
        super::assert_blocking_allowed();
        let through = reader.head().map_err(storage)?;
        let mut commands = Vec::new();
        reader
            .scan(after, through, |row| {
                commands.extend(super::transcript::client_id(&row));
                Ok(())
            })
            .map_err(storage)?;
        let mut seen = lock(seen);
        seen.through = seen.through.max(through);
        seen.commands.extend(commands);
        Ok(seen.commands.contains(id))
    }
}

#[derive(Debug, Clone)]
enum RunState {
    Running(Steering),
    Idle(Result<Option<RunOutcome>, TurnError>),
}

#[cfg(test)]
#[test]
fn an_inherited_descriptor_cannot_delay_or_release_the_next_writer() {
    use verona_store::{catalog::ModelIndexer, sessions::SessionError};

    let dir = tempfile::tempdir().unwrap();
    let store = ProjectStore::open(dir.path(), Arc::new(ModelIndexer)).unwrap();
    let id = SystemIdGen.next_id::<SessionId>();
    let owner = store.try_session_writer(id).unwrap();
    // Model a launch between fork and exec without depending on its timing.
    let inherited = owner.duplicate_descriptor().unwrap();
    let busy = || {
        assert!(matches!(
            store.try_session_writer(id),
            Err(SessionError::ActiveWriter(held)) if held == id
        ));
    };
    busy();
    drop(owner);
    let successor = store.try_session_writer(id).unwrap();
    drop(inherited);
    busy();
    drop(successor);
    store.try_session_writer(id).unwrap();
}

/// The catalog that a session recorded, which never changes. A session from
/// before sessions recorded a catalog uses the engine's.
struct SessionCatalog(Arc<Catalog>);

// Summarize the catalog, whose own `Debug` lists every model (#975).
impl std::fmt::Debug for SessionCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCatalog")
            .field("models", &self.0.len())
            .field("snapshot_date", &self.0.snapshot_date())
            .finish()
    }
}

#[derive(Debug)]
struct Active {
    stopping: Arc<AtomicBool>,
    commands: Arc<verona_commands::registry::Registry>,
    environment: Option<Arc<dyn Environment>>,
    reader: SessionReader,
    // Held while an idle writer commits. Blocking work waits for it with
    // `blocking_lock`, and async code awaits it, so no worker is held.
    writer: tokio::sync::Mutex<Option<AgentLoop>>,
    approvals: Arc<Approvals>,
    questions: Arc<crate::questions::Broker>,
    catalog: SessionCatalog,
    phase: watch::Sender<RunState>,
    submissions: Arc<Submissions>,
    // The order in which commands from every client apply.
    line: Arc<order::Line>,
    received: Mutex<Receipts>,
    // Drop last so the writer stays exclusive through cleanup.
    _lease: SessionLease,
}

/// Cloneable handle for one session. When the last handle and its active run
/// finish, its writer is dropped. The durable session can be resumed later.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    inner: Arc<Active>,
}

impl SessionHandle {
    /// The durable session ID used in subsequent commands.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the in-process API; the WireSession impl in engine/wire.rs forwards to it"
    )]
    pub fn id(&self) -> SessionId {
        self.inner.reader.id()
    }

    /// Independent read access and the client's replay/live event stream.
    #[must_use]
    pub fn reader(&self) -> SessionReader {
        self.inner.reader.clone()
    }

    /// Watches the current unanswered questions for this writer. New clients
    /// see the full current set before waiting for changes. Pending approvals
    /// do not survive writer restart (tracked in issue #401).
    #[must_use]
    pub fn approvals(&self) -> watch::Receiver<Vec<ApprovalRequest>> {
        self.inner.approvals.subscribe()
    }

    /// Watches this writer's structured questions. Keeping a receiver attached
    /// enables interactive questions for this session. Drops and reconnects
    /// observe the current outstanding list until the configured deadline.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the in-process API; the WireSession impl in engine/wire.rs turns this receiver into the wire stream"
    )]
    pub fn questions(&self) -> watch::Receiver<Vec<verona_protocol::wire::PendingQuestion>> {
        self.inner.questions.subscribe()
    }

    /// Waits until the current model/tool turn is idle, reporting any
    /// provider or execution failure to the caller. Returns the last turn's
    /// outcome or `None` before the first turn on this writer.
    ///
    /// # Errors
    ///
    /// When the turn fails or the writer is gone. If no provider could serve
    /// the turn's role, the message gives the reason for each one, which can
    /// hold the path of a key file.
    pub async fn wait_idle(&self) -> Result<Option<RunOutcome>, ErrorInfo> {
        self.turn_end().await.map_err(|error| error.info)
    }

    /// Waits as [`wait_idle`](Self::wait_idle) does, for a host that passes the
    /// error on to a client. The error is the one that the session's events
    /// report, without paths and without text of the conversation.
    ///
    /// # Errors
    ///
    /// As for [`wait_idle`](Self::wait_idle).
    pub async fn wait_idle_for_client(&self) -> Result<Option<RunOutcome>, ErrorInfo> {
        self.turn_end().await.map_err(|error| error.client)
    }

    async fn turn_end(&self) -> Result<Option<RunOutcome>, TurnError> {
        let mut phase = self.inner.phase.subscribe();
        loop {
            if let RunState::Idle(result) = phase.borrow_and_update().clone() {
                return result;
            }
            #[expect(
                clippy::map_err_ignore,
                reason = "a watch fails only when its sender is gone, which the message says"
            )]
            phase
                .changed()
                .await
                .map_err(|_| TurnError::broken(invalid("writer closed"), "writer closed"))?;
        }
    }

    async fn suspend(&self) -> Result<(), ErrorInfo> {
        // Pair with dispatch_idle and run_pending_child before deciding that
        // an idle writer has no work left to settle. They hold the writer
        // while they commit.
        let current = {
            let _writer = self.inner.writer.lock().await;
            self.inner.phase.borrow().clone()
        };
        if let RunState::Running(steering) = current {
            let receipt = steering.interrupt(None).await;
            // The writer publishes Idle after journaling the terminal outcome.
            if let Err(error) = self.turn_end().await
                && error.broken
            {
                return Err(error.info);
            }
            match receipt {
                Ok(_) | Err(SteeringError::RunEnded) => {}
                Err(error) => return Err(storage(error)),
            }
        }
        Ok(())
    }

    /// Records a client's resume of this already open session. It commits, so
    /// the open calls it on its blocking thread.
    fn resume(&self, id: &ClientCommandId) -> CommandResult {
        if self.received(id)? {
            return Ok(());
        }
        let mut writer = self.inner.writer.blocking_lock();
        let agent = writer
            .as_mut()
            .ok_or_else(|| invalid("a turn is already running"))?;
        record_resume(agent.session_mut(), id)
    }

    /// Whether the journal has this command already. This reads the journal,
    /// so it runs on a blocking thread.
    fn received(&self, id: &ClientCommandId) -> Result<bool, ErrorInfo> {
        Receipts::contains(&self.inner.received, &self.inner.reader, id)
    }

    /// Submits session input, controls, interrupts, or a pending approval
    /// answer. Returns once the writer has accepted the command. Identical
    /// command IDs are coalesced, also when callers submit concurrently.
    ///
    /// The command takes its place in the session's order when the returned
    /// future is first polled. Input and controls apply in that order. An
    /// answer waits for no other command, and an interrupt waits only while
    /// no turn runs. A rejected command does not stop the ones after it.
    ///
    /// # Errors
    ///
    /// The submitting client receives a correlated rejection for invalid,
    /// unsupported or uncommitted commands. Shutdown semantics are tracked
    /// in issue #399.
    #[expect(
        clippy::same_name_method,
        reason = "the in-process API; the WireSession impl in engine/wire.rs forwards to it"
    )]
    pub async fn submit(&self, command: ClientCommand) -> Result<(), Rejection> {
        let id = command.id.clone();
        let session = command.command.session();
        let result = if session == Some(self.id()) {
            self.submit_once(command).await
        } else {
            Err(invalid("command addresses a different session"))
        };
        result.map_err(|error| Rejection::new(id, session, error))
    }

    async fn submit_once(&self, command: ClientCommand) -> CommandResult {
        // Drivers start in any order, so take the place here. Do it before the ID
        // is registered, so that a command behind a repeat is behind the original.
        let place = self.inner.line.join();
        let (reply, rx) = oneshot::channel();
        if self.inner.submissions.wait(&command.id, reply) {
            // The driver owns the dispatch once submitted. A disconnected
            // client can retry the ID and obtain the same receipt. The guard
            // answers every waiter however the driver ends.
            let guard = SubmitGuard::new(Arc::clone(&self.inner.submissions), command.id.clone());
            let handle = self.clone();
            let driver = async move {
                let result = handle.apply(command, &place).await;
                guard.answer(&result);
            };
            #[expect(
                clippy::disallowed_methods,
                reason = "the driver outlives a client that disconnects, and SubmitGuard answers its waiters however it ends"
            )]
            tokio::spawn(verona_log::Span::current().instrument(driver));
        } else {
            drop(place);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the reply fails only when its sender is gone, which the message says"
        )]
        rx.await.map_err(|_| invalid("command driver closed"))?
    }

    async fn apply(&self, command: ClientCommand, place: &Place) -> CommandResult {
        let id = command.id.clone();
        if self.idle(move |handle| handle.received(&id)).await?? {
            return Ok(());
        }
        if let Command::AnswerQuestion {
            operation, answer, ..
        } = command.command
        {
            return self
                .inner
                .questions
                .answer(operation, answer, command.id)
                .await;
        }
        if let Command::AnswerApproval {
            approval, answer, ..
        } = command.command
        {
            self.inner
                .approvals
                .answer(&approval, answer)
                .map_err(|e| ErrorInfo::new(ErrorKind::UnknownApproval, e))?;
            lock(&self.inner.received).commands.insert(command.id);
            return Ok(());
        }
        let action = match command.command {
            Command::InvokeCommand {
                name,
                arguments,
                input,
                grants,
                ..
            } => {
                // The protocol carries the name as the user typed it, so it
                // is parsed here, at the engine's edge.
                let name = verona_commands::command::CommandName::from_typed(&name)
                    .map_err(|error| invalid(format!("invalid command name {name:?}: {error}")))?;
                let template = self
                    .inner
                    .commands
                    .template(name.as_str())
                    .ok_or_else(|| invalid(format!("unknown local command /{name}")))?;
                let call =
                    crate::commands::Prepared::new(template, &arguments, input.as_deref(), grants)
                        .map_err(invalid)?;
                if call.rendered.result_contract.is_some() {
                    Action::Command(Box::new(call))
                } else {
                    Action::Message(Arc::new(
                        Incoming::user(
                            vec![verona_protocol::command::InputPart::text(
                                call.rendered.goal,
                            )],
                            self.inner.environment.as_ref(),
                        )
                        .await?,
                    ))
                }
            }
            Command::SendMessage { content, .. } => Action::Message(Arc::new(
                Incoming::user(content, self.inner.environment.as_ref()).await?,
            )),
            Command::SetControl { control, .. } => {
                Action::Control(with_model_id(control, &self.inner.catalog.0))
            }
            Command::Interrupt { .. } => return self.interrupt(command.id, place).await,
            Command::Shutdown { .. } => return Err(invalid("durable shutdown is not supported")),
            _ => return Err(invalid("unsupported session command")),
        };
        place.wait().await;
        self.dispatch(&command.id, action).await
    }

    /// Interrupts the running turn at once. A command in front may be waiting
    /// for that turn to end, so this does not wait for its place. While no
    /// turn runs, it waits for the commands in front, and interrupts the turn
    /// that one of them starts.
    async fn interrupt(&self, id: ClientCommandId, place: &Place) -> CommandResult {
        let mut phase = self.inner.phase.subscribe();
        loop {
            let current = tokio::select! {
                biased;
                // The sender is in `self.inner`, so this ends only with a turn.
                Ok(running) = phase.wait_for(|phase| matches!(phase, RunState::Running(_))) => {
                    running.clone()
                }
                // A command that starts a turn changes the phase before it
                // gives up its place, so this look at the phase sees the turn.
                () = place.wait() => self.inner.phase.borrow().clone(),
            };
            let RunState::Running(steering) = current else {
                return Err(invalid("the session is idle"));
            };
            match steering.interrupt(Some(id.clone())).await {
                Ok(_) => return Ok(()),
                // The turn ended first. Wait until the writer is idle again,
                // because a command in front can start another turn.
                Err(SteeringError::RunEnded) => phase_change(&mut phase).await?,
                Err(error) => return Err(storage(error)),
            }
        }
    }

    /// Submit an exact offline preview as explicit user work. Authenticate
    /// the caller and placement independently of the package. Supply only
    /// grants approved for this attempt. The preview must match this
    /// session's recorded package revision when the writer accepts it.
    ///
    /// This host API adds no protocol command or model tool. It returns
    /// after the writer accepts the work, as [`Self::submit`] does.
    ///
    /// # Errors
    ///
    /// Rejects denied invocations, stale previews, unavailable requirements,
    /// unrequested grants and failed commits without entering a scope.
    pub async fn invoke_typed_command(
        &self,
        caller: CommandCaller,
        placement: CommandPlacement,
        preview: CommandPreview,
        grants: Vec<ResourceName>,
    ) -> Result<(), ErrorInfo> {
        let place = self.inner.line.join();
        let call = crate::commands::Prepared::typed(caller, placement, &preview, grants)
            .map_err(invalid)?;
        // The accepted text and evidence are owned by the call. Release
        // the compiler and bound schemas before waiting on other turns.
        drop(preview);
        place.wait().await;
        self.dispatch(&engine_command_id(), Action::Command(Box::new(call)))
            .await
    }

    /// Resolves a new user prompt while the caller may still cancel attachment
    /// preparation. Returns false if cancelled before submission. Once the
    /// message is accepted, interrupt it through the usual session command.
    ///
    /// The prompt takes its place among the session's commands as
    /// [`Self::submit`] does. The caller may also cancel while it waits there.
    ///
    /// # Errors
    ///
    /// Returns an attachment, storage or writer error if acceptance fails.
    pub async fn send_interruptible_prompt(
        &self,
        parts: Vec<verona_protocol::command::InputPart>,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<bool, ErrorInfo> {
        let place = self.inner.line.join();
        let ready = async {
            let input = Incoming::user(parts, self.inner.environment.as_ref()).await?;
            place.wait().await;
            Ok::<_, ErrorInfo>(input)
        };
        let input = tokio::select! {
            biased;
            _ = cancelled.wait_for(|cancel| *cancel) => return Ok(false),
            input = ready => input?,
        };
        let id = engine_command_id();
        self.dispatch(&id, Action::Message(Arc::new(input))).await?;
        Ok(true)
    }

    /// Record a notice observed by the host. A notice arriving in flight is
    /// durably queued until the tool round settles. An idle session presents it
    /// with the next user turn. The host supplies the observation, never a client actor label.
    /// A notice does not wait for the clients' commands.
    ///
    /// # Errors
    ///
    /// Returns the rejection when the writer cannot record the notice.
    pub async fn notify(&self, notice: Notice) -> Result<(), ErrorInfo> {
        let id = engine_command_id();
        let input = Incoming::notice(notice)
            .map_err(|e| ErrorInfo::new(ErrorKind::Internal, ErrorChain::new(&e).to_string()))?;
        self.dispatch(&id, Action::Message(Arc::new(input))).await
    }

    async fn dispatch(&self, command_id: &ClientCommandId, action: Action) -> CommandResult {
        let action = Arc::new(action);
        loop {
            let mut phase = self.inner.phase.subscribe();
            let idle = {
                let (id, action) = (command_id.clone(), Arc::clone(&action));
                self.idle(move |handle| handle.dispatch_idle(&id, &action))
            };
            let Some(steering) = idle.await?? else {
                return Ok(());
            };
            let id = Some(command_id.clone());
            let result = match &*action {
                Action::Command(_) => {
                    phase_change(&mut phase).await?;
                    continue;
                }
                Action::Message(item) => {
                    steering.send_input(Arc::clone(item), id).await.map(|_| ())
                }
                Action::Control(control) => {
                    steering.set_control(control.clone(), id).await.map(|_| ())
                }
            };
            match result {
                Err(SteeringError::RunEnded) => {
                    // Finishing the old run may race an accepted caller. Try
                    // the same untouched command against the next idle writer.
                    phase_change(&mut phase).await?;
                }
                Err(e) => return Err(storage(e)),
                Ok(()) => return Ok(()),
            }
        }
    }

    /// Runs `work` with this handle on a blocking thread. Use it for work on
    /// the idle writer, which commits, and for finding a command's receipt,
    /// which reads the journal.
    async fn idle<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Result<T, ErrorInfo> {
        let handle = self.clone();
        Ok(blocking::run("the session writer", move || work(&handle)).await?)
    }

    /// Runs the writer's turn as one task, with each poll of the turn on the
    /// blocking pool. Its commits, and the rest of its synchronous work,
    /// then never hold a runtime worker.
    fn launch(&self, mut agent: AgentLoop) {
        self.inner
            .phase
            .send_replace(RunState::Running(agent.steering()));
        let turn = async move {
            let result = std::panic::AssertUnwindSafe(agent.run())
                .catch_unwind()
                .await;
            let Ok(result) = result else {
                let message = "session writer panicked";
                let info = ErrorInfo::new(ErrorKind::Internal, message);
                let error = TurnError::broken(info, message);
                agent.report(error.client.clone());
                return (None, Err(error));
            };
            let result = finish_turn(&mut agent, result);
            (Some(agent), result)
        };
        // Capture the submitting worker's scope before crossing the task boundary.
        let turn = blocking::off_workers(turn);
        let inner = Arc::clone(&self.inner);
        #[expect(
            clippy::disallowed_methods,
            reason = "the turn outlives the command that starts it, and the task reports how it ended through `phase`"
        )]
        tokio::spawn(async move {
            // An error means the runtime is shutting down and dropped the turn.
            let (agent, outcome) = turn.await.unwrap_or_else(|error| {
                let error = TurnError::broken(error.into(), "the turn did not finish");
                (None, Err(error))
            });
            // Until now the writer looked busy, so other callers waited for
            // this change of phase. Return the writer and report it idle
            // together.
            let mut writer = inner.writer.lock().await;
            *writer = agent;
            inner.phase.send_replace(RunState::Idle(outcome));
        });
    }

    fn dispatch_idle(
        &self,
        id: &ClientCommandId,
        action: &Action,
    ) -> Result<Option<Steering>, ErrorInfo> {
        let mut writer = self.inner.writer.blocking_lock();
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(invalid("the host is stopping"));
        }
        let Some(agent) = writer.as_mut() else {
            return match &*self.inner.phase.borrow() {
                RunState::Running(steering) => Ok(Some(steering.clone())),
                RunState::Idle(_) => Err(invalid("the session writer has stopped")),
            };
        };
        match action {
            Action::Command(call) => {
                if let Some(role) = &call.rendered.role {
                    let settings = agent.session.settings().map_err(storage)?;
                    agent
                        .providers
                        .candidates_at(&settings, role, agent.session.env().clock.now())
                        .map_err(|e| invalid(agent.providers.describe(&agent.session, &e)))?;
                }
                let setup = &agent.setup;
                agent
                    .session
                    .with_command(id, |session| {
                        call.enter(session, &setup.preamble, &setup.tools)
                    })
                    .map_err(|error| match error {
                        crate::commands::EnterError::Session(error) => storage(error),
                        error => invalid(ErrorChain::new(&error).to_string()),
                    })?;
                #[expect(
                    clippy::expect_used,
                    reason = "the let-else above returned unless the writer was present, and its lock is still held"
                )]
                self.launch(writer.take().expect("writer checked above"));
            }
            Action::Message(input) => {
                if input.actor == ActorRef::Harness {
                    agent
                        .session_mut()
                        .with_command(id, |s| s.queue_input(input))
                        .map_err(storage)?;
                    return Ok(None);
                }
                agent
                    .session_mut()
                    .with_command(id, |s| s.receive_input(input))
                    .map_err(storage)?;
                #[expect(
                    clippy::expect_used,
                    reason = "the let-else above returned unless the writer was present, and its lock is still held"
                )]
                self.launch(writer.take().expect("writer checked above"));
            }
            Action::Control(control) => {
                agent
                    .session_mut()
                    .with_command(id, |s| s.set_control(control.clone()))
                    .map_err(storage)?;
            }
        }
        Ok(None)
    }
}

/// A fresh client command id for input that no client command carries: a
/// host's notice or an interruptible prompt. It is the text of a generated
/// `verona_model::id::CommandId`.
fn engine_command_id() -> ClientCommandId {
    let id: verona_model::id::CommandId = SystemIdGen.next_id();
    ClientCommandId::new(id.to_string())
}

/// The callers waiting on each command a session is applying, by command
/// ID. A retry of a command that is still being applied waits for the same
/// answer instead of starting a second driver.
#[derive(Debug, Default)]
struct Submissions(Mutex<BTreeMap<ClientCommandId, Vec<oneshot::Sender<CommandResult>>>>);

impl Submissions {
    /// Add `reply` to the callers waiting on `id`. Returns true if no driver
    /// is applying `id` yet, in which case the caller must start one.
    fn wait(&self, id: &ClientCommandId, reply: oneshot::Sender<CommandResult>) -> bool {
        let mut waiting = lock(&self.0);
        if let Some(replies) = waiting.get_mut(id) {
            replies.push(reply);
            false
        } else {
            waiting.insert(id.clone(), vec![reply]);
            true
        }
    }

    /// Send `result` to every caller waiting on `id`. A later submission of
    /// `id` starts a new driver.
    fn answer(&self, id: &ClientCommandId, result: &CommandResult) {
        let replies = lock(&self.0).remove(id).unwrap_or_default();
        for reply in replies {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when nobody waits for the answer any more"
            )]
            let _ = reply.send(result.clone());
        }
    }
}

/// Answers the callers waiting on one command, however its driver ends. If
/// the guard is dropped without [`answer`](Self::answer), because applying
/// the command panicked or the driver task was dropped, it answers them with
/// an internal error, as [`SessionHandle::launch`] does for a writer that
/// panics. Otherwise the submitter and every retry would wait forever.
#[derive(Debug)]
struct SubmitGuard {
    submissions: Arc<Submissions>,
    // Taken once the waiters are answered.
    id: Option<ClientCommandId>,
}

impl SubmitGuard {
    fn new(submissions: Arc<Submissions>, id: ClientCommandId) -> Self {
        Self {
            submissions,
            id: Some(id),
        }
    }

    /// Send `result` to every caller waiting on the command and disarm the
    /// guard.
    fn answer(mut self, result: &CommandResult) {
        if let Some(id) = self.id.take() {
            self.submissions.answer(&id, result);
        }
    }
}

impl Drop for SubmitGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let error = ErrorInfo::new(
                ErrorKind::Internal,
                "command driver stopped before answering",
            );
            self.submissions.answer(&id, &Err(error));
        }
    }
}

enum Action {
    Command(Box<crate::commands::Prepared>),
    Message(Arc<Incoming>),
    Control(Control),
}

#[cfg(test)]
mod command_id_tests {
    use super::*;

    #[test]
    fn an_engine_command_id_is_the_text_of_a_fresh_model_command_id() {
        let ids = [engine_command_id(), engine_command_id()];
        for id in &ids {
            assert!(id.as_str().parse::<verona_model::id::CommandId>().is_ok());
        }
        assert_ne!(ids[0], ids[1]);
    }
}

#[cfg(test)]
mod submit_guard_tests {
    use super::*;

    fn internal(result: Result<CommandResult, oneshot::error::TryRecvError>) {
        let error = result
            .expect("the waiter was answered")
            .expect_err("the answer is an error");
        assert_eq!(error.kind, ErrorKind::Internal);
    }

    #[test]
    fn a_dropped_guard_answers_every_waiter_with_an_internal_error() {
        let submissions = Arc::new(Submissions::default());
        let id = ClientCommandId::from("command/1");
        let (first, mut first_rx) = oneshot::channel();
        assert!(submissions.wait(&id, first));
        let guard = SubmitGuard::new(Arc::clone(&submissions), id.clone());
        let (retry, mut retry_rx) = oneshot::channel();
        assert!(
            !submissions.wait(&id, retry),
            "a retry waits on the running driver"
        );

        drop(guard);

        internal(first_rx.try_recv());
        internal(retry_rx.try_recv());
        let (next, _next_rx) = oneshot::channel();
        assert!(
            submissions.wait(&id, next),
            "a later retry starts a new driver"
        );
    }

    #[test]
    fn an_answered_guard_sends_the_result_to_every_waiter() {
        let submissions = Arc::new(Submissions::default());
        let id = ClientCommandId::from("command/1");
        let (first, mut first_rx) = oneshot::channel();
        assert!(submissions.wait(&id, first));
        let guard = SubmitGuard::new(Arc::clone(&submissions), id.clone());
        let (retry, mut retry_rx) = oneshot::channel();
        assert!(!submissions.wait(&id, retry));

        guard.answer(&Ok(()));

        assert_eq!(first_rx.try_recv(), Ok(Ok(())));
        assert_eq!(retry_rx.try_recv(), Ok(Ok(())));
        let (next, _next_rx) = oneshot::channel();
        assert!(submissions.wait(&id, next));
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the driver and checks its panic"
    )]
    async fn a_driver_that_panics_answers_its_waiters() {
        let submissions = Arc::new(Submissions::default());
        let id = ClientCommandId::from("command/1");
        let (first, mut first_rx) = oneshot::channel();
        assert!(submissions.wait(&id, first));
        let guard = SubmitGuard::new(submissions, id);

        let driver = tokio::spawn(async move {
            let _guard = guard;
            // Unwind without the panic hook, which would print to stderr.
            std::panic::resume_unwind(Box::new("apply panicked"));
        });

        assert!(driver.await.expect_err("the driver panics").is_panic());
        internal(first_rx.try_recv());
    }
}
