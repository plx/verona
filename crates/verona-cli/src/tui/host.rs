//! The deliberate transition from inspection to a single live writer (#1646, #1647).
//!
//! Keep setup in an owned future. Esc requests cancellation between stages.
//! Process exit also interrupts credential helpers. Once `Engine::open` has
//! begun, always await its result and suspend any unwanted writer. Returning
//! to inspection never implies a retry.

#[cfg(test)]
mod tests;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use futures::{FutureExt, future::BoxFuture};
use ratatui::layout::{Constraint, Layout, Rect};
use tokio::sync::mpsc;
use verona_config::schema::BUDGETS;
use verona_core::{
    api::SessionReader,
    budgets::{Limits, Quota},
};
use verona_model::{
    id::{ProjectId, Seq, SessionId},
    invocation::DispatchStatus,
    operation::OperationState,
};
use verona_store::sessions::SessionError;
use verona_types::{AbsolutePath, ModelId, PermissionMode, RoleId};

use super::{
    Action, Id, KeyCode, Node, Role, Ui,
    controls::{Anchor, Viewport, wrap},
    history::Position,
    safe,
    semantic::NAVIGATION,
    sessions::Sessions,
};
use crate::{
    args::{LoggingArgs, RunArgs, TuiArgs},
    run::{
        TerminalEngine, TerminalSetup,
        foreground::{Foreground, SuspendFailure, after_close},
    },
    runtime::Interrupt,
    settings::providers::SelectModelError,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Start,
    Resume,
    Confirm,
    Dismiss,
    Compose,
    Info,
    Details,
    Field(usize, usize),
}

/// Freeze exactly the identity confirmed by the user. The inspected
/// sequence is explanatory only and never enters a writer command.
struct Resume {
    session: SessionId,
    project: ProjectId,
    inspected: Option<(Seq, Seq)>,
}

impl Resume {
    fn selected(sessions: &Sessions, position: Option<&Position>) -> Option<Self> {
        let (session, project) = sessions.selected_recording()?;
        let inspected = position
            .filter(|p| p.session == session && p.project == *project)
            .map(|p| (p.applied, p.head));
        Some(Self {
            session,
            project: project.clone(),
            inspected,
        })
    }

    fn confirmation(&self) -> Vec<String> {
        let mut lines = vec![
            super::sessions::project_label(&self.project),
            format!("Session {}", self.session),
        ];
        if let Some((applied, head)) = self.inspected {
            lines.push(format!(
                "Inspecting event {applied} · last seen head {head}"
            ));
            if applied < head {
                lines.push("This older pin stays read only.".into());
            }
        }
        lines.extend([
            "Continue at the current head. No rewind or fork.".into(),
            "Opening can record recovery. No prompt is sent.".into(),
            "Recorded model and permissions apply.".into(),
            "Checkout trust and provider access are checked again.".into(),
            "Configured helpers, services and hooks may start.".into(),
        ]);
        lines
    }
}

/// Counts at the reconciled head, including previous interruptions. An
/// unknown outcome never licenses another attempt.
struct Recovery {
    cancelled: usize,
    effects: usize,
    dispatches: usize,
}

impl Recovery {
    fn read(reader: &SessionReader, head: Seq) -> Result<Self> {
        let state = reader.state_at(head)?;
        let operations = |status| {
            state
                .operations
                .records()
                .filter(|r| r.state == status)
                .count()
        };
        Ok(Self {
            cancelled: operations(OperationState::Cancelled),
            effects: operations(OperationState::Unknown),
            dispatches: state
                .invocations
                .records()
                .filter(|r| r.status == DispatchStatus::Unknown)
                .count(),
        })
    }
}

struct LiveSettings {
    session: SessionId,
    project: ProjectId,
    head: Seq,
    trusted: bool,
    role: RoleId,
    requested: ModelId,
    mode: PermissionMode,
    limits: Limits,
    recovery: Option<Recovery>,
}

impl LiveSettings {
    fn read(
        reader: &SessionReader,
        project: ProjectId,
        trusted: bool,
        requested: ModelId,
        resumed: bool,
    ) -> Result<Self> {
        let head = reader.head()?;
        let settings = reader.settings_at(head)?;
        let limits = settings
            .ambient()
            .get(BUDGETS.name)
            .cloned()
            .map(toml::Value::try_into::<Limits>)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            session: reader.id(),
            project,
            head,
            trusted,
            role: settings.role().clone(),
            requested,
            mode: settings.permission_mode(),
            limits,
            recovery: resumed.then(|| Recovery::read(reader, head)).transpose()?,
        })
    }

    fn lines(&self) -> Vec<String> {
        let trust = if self.trusted { "trusted" } else { "untrusted" };
        let mut lines = vec![
            super::sessions::project_label(&self.project),
            format!("Session {}", self.session),
            format!("Checkout {trust}   ·   Permissions {}", self.mode.as_str()),
            format!("Role {}", self.role),
            format!("Requested model {}", self.requested),
            format!("Journal head {} at open", self.head),
        ];
        if let Some(recovery) = &self.recovery {
            lines.push(format!(
                "Cancelled calls {} · Unknown effects {}",
                recovery.cancelled, recovery.effects
            ));
            lines.push(format!("Unknown provider outcomes {}", recovery.dispatches));
            lines.push("Resume sent no prompt. Check unknown effects first.".into());
        } else {
            lines.push("No prompt sent by opening. Dispatch is recorded later.".into());
        }
        let session = &self.limits.session;
        if session == &Quota::default() {
            lines.push("Session budget · no ceiling".into());
        } else {
            if self.recovery.is_none() {
                lines.push("Session budget · cumulative ceilings".into());
            }
            if let Some(limit) = session.iterations {
                lines.push(format!("  {limit} model invocations"));
            }
            if let Some(tokens) = session.tokens {
                lines.push(format!("  {} provider tokens", tokens.get()));
            }
            if let Some(cost) = session.cost_microusd {
                lines.push(format!("  {} millionths of USD", cost.get()));
            }
            if let Some(elapsed) = session.elapsed_ms {
                lines.push(format!("  {} ms from session creation", elapsed.get()));
            }
        }
        if self.limits.child != Quota::default()
            || self.limits.scope != Quota::default()
            || !self.limits.scopes.is_empty()
        {
            lines.push("Additional child or scope budgets apply.".into());
        }
        lines
    }
}

pub(super) struct Opened {
    pub(super) writer: Foreground,
    info: LiveSettings,
}

impl Opened {
    pub(super) fn project(&self) -> ProjectId {
        self.info.project.clone()
    }

    pub(super) fn head(&self) -> Seq {
        self.info.head
    }

    pub(super) fn role(&self) -> RoleId {
        self.info.role.clone()
    }
}

enum Outcome {
    Open(Box<Opened>),
    Cancelled(Option<SessionId>),
    Failed(&'static str),
}

/// Deny raw provider errors, values and paths to the screen. An ordinary
/// setup failure leaves all read-only controls and their selections intact.
fn setup_failure(error: &anyhow::Error, resumed: bool) -> Outcome {
    if let Some(reason) = TerminalSetup::refusal(error) {
        Outcome::Failed(reason)
    } else if error.is::<SelectModelError>() && resumed {
        Outcome::Failed("Recorded provider unavailable. Check credentials and model.")
    } else if error.is::<SelectModelError>() {
        Outcome::Failed("No usable model. Check provider settings and credentials.")
    } else {
        Outcome::Failed("Live setup failed. Check settings with verona doctor.")
    }
}

async fn open(
    args: RunArgs,
    logging: LoggingArgs,
    resume: Option<(SessionId, ProjectId)>,
    interrupt: &mut Interrupt,
    cancelled: &AtomicBool,
) -> Result<Outcome> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(Outcome::Cancelled(None));
    }
    let resumed = resume.is_some();
    let setup = match interrupt
        .resolving(move || TerminalSetup::load(args, logging, resume))
        .await
    {
        Ok(Some(setup)) if !cancelled.load(Ordering::Relaxed) => setup,
        Ok(_) => return Ok(Outcome::Cancelled(None)),
        Err(error) => return Ok(setup_failure(&error, resumed)),
    };
    let TerminalEngine {
        engine,
        opening,
        project,
        trusted,
        requested,
    } = match interrupt.until(Box::pin(setup.build())).await {
        Ok(Some(host)) => host,
        Ok(None) => return Ok(Outcome::Cancelled(None)),
        Err(error) => return Ok(setup_failure(&error, resumed)),
    };
    if cancelled.load(Ordering::Relaxed) {
        after_close(Ok(()), engine.suspend().await)?;
        return Ok(Outcome::Cancelled(None));
    }
    // Foreground owns cleanup on a failed open. Even after a cancellation
    // await the result so that a late writer can be suspended.
    let writer = match Foreground::open(engine, opening).await {
        Ok(writer) => writer,
        Err(error) => {
            // An open error can name the store or repeat model configuration.
            if let Some(failure) = error.downcast_ref::<SuspendFailure>() {
                return Err((*failure).into());
            }
            return Ok(Outcome::Failed(
                if matches!(
                    error.downcast_ref::<SessionError>(),
                    Some(SessionError::ActiveWriter(_))
                ) {
                    "Another writer is active. History remains read only."
                } else {
                    "Could not open the live session."
                },
            ));
        }
    };
    let info = writer
        .reader()
        .offload(move |reader| LiveSettings::read(reader, project, trusted, requested, resumed))
        .await;
    let Ok(info) = info else {
        // Recorded settings can include private layer data. Never enable
        // input if the current writer's controls cannot be established.
        after_close(Ok(()), writer.close().await)?;
        return Ok(Outcome::Failed(
            "Cannot verify the session settings. Writer closed.",
        ));
    };
    Ok(Outcome::Open(Box::new(Opened { writer, info })))
}

struct Pending {
    cancelled: Arc<AtomicBool>,
    stop: mpsc::Sender<()>,
    work: BoxFuture<'static, (Result<Outcome>, Interrupt)>,
}

impl Pending {
    fn new(args: RunArgs, logging: LoggingArgs, resume: Option<(SessionId, ProjectId)>) -> Self {
        let (stop, mut interrupt) = Interrupt::forwarded();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let work = async move {
            let result = open(args, logging, resume, &mut interrupt, &flag).await;
            (result, interrupt)
        }
        .boxed();
        Self {
            cancelled,
            stop,
            work,
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn stopping(&self) {
        self.cancel();
        // Two queued presses already cover the stop and the expedited
        // credential deadline. A closed channel means setup has finished.
        match self.stop.try_send(()) {
            Ok(())
            | Err(mpsc::error::TrySendError::Closed(()) | mpsc::error::TrySendError::Full(())) => {}
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Page {
    #[default]
    Closed,
    Confirm,
    Waiting,
    Ready,
    Cancelled(Option<SessionId>),
    Failed(&'static str),
}

/// The ready summary can be revisited through Info. A second Start is
/// unavailable while a writer or any stage of setup is outstanding.
#[derive(Default)]
pub(super) struct Host {
    options: Option<(RunArgs, LoggingArgs)>,
    resume: Option<Resume>,
    pending: Option<Pending>,
    page: Page,
    info: Option<LiveSettings>,
    anchor: Anchor,
    viewport: Viewport,
}

pub(super) struct Reply(Result<Outcome>, Interrupt);

impl Host {
    pub(super) fn configure(&mut self, args: &TuiArgs, logging: &LoggingArgs) {
        self.options = Some((
            RunArgs {
                cwd: args.cwd.clone(),
                model: args.model.clone(),
                permission_mode: args.permission_mode,
                config: args.config.clone(),
                ..RunArgs::default()
            },
            logging.clone(),
        ));
    }

    pub(super) fn modal(&self) -> bool {
        !matches!(self.page, Page::Closed)
    }

    pub(super) fn key(&self, key: KeyCode) -> Option<Id> {
        if !self.modal() {
            return match key {
                KeyCode::Char('n') => Some(Id::Host(Control::Start)),
                KeyCode::Char('R') => Some(Id::Host(Control::Resume)),
                KeyCode::Char('u') => Some(Id::Host(Control::Info)),
                _ => None,
            };
        }
        match key {
            KeyCode::Char('q') => Some(Id::Quit),
            KeyCode::Esc => Some(Id::Host(Control::Dismiss)),
            KeyCode::Enter if matches!(self.page, Page::Confirm) => {
                Some(Id::Host(Control::Confirm))
            }
            KeyCode::Char('l') | KeyCode::Enter if matches!(self.page, Page::Ready) => {
                Some(Id::Host(Control::Compose))
            }
            _ => None,
        }
    }

    pub(super) fn act(
        &mut self,
        control: Control,
        action: Action,
        project: &AbsolutePath,
        sessions: &Sessions,
        position: Option<&Position>,
    ) {
        if control == Control::Details {
            self.viewport.scroll(&mut self.anchor, action);
            return;
        }
        self.anchor = Anchor::Start;
        match control {
            Control::Start if self.info.is_none() && self.pending.is_none() => {
                self.resume = None;
                self.page = Page::Confirm;
            }
            Control::Resume if self.info.is_none() && self.pending.is_none() => {
                if let Some(resume) = Resume::selected(sessions, position) {
                    self.resume = Some(resume);
                    self.page = Page::Confirm;
                }
            }
            Control::Confirm if matches!(self.page, Page::Confirm) => {
                if let Some((mut args, logging)) = self.options.clone() {
                    args.cwd = Some(project.clone().into_path_buf());
                    let resume = self.resume.as_ref().map(|target| {
                        // These flags choose controls only for new sessions.
                        args.model = None;
                        args.permission_mode = None;
                        (target.session, target.project.clone())
                    });
                    self.pending = Some(Pending::new(args, logging, resume));
                    self.page = Page::Waiting;
                }
            }
            Control::Info if self.info.is_some() => self.page = Page::Ready,
            Control::Dismiss | Control::Compose => {
                if let Some(pending) = &self.pending {
                    pending.cancel();
                } else {
                    self.page = Page::Closed;
                }
            }
            _ => {}
        }
    }

    /// Poll this alongside keys, signals and the other panels' completions.
    /// Losing a select branch never drops the underlying open.
    pub(super) async fn wait(&mut self) -> Reply {
        let Some(pending) = &mut self.pending else {
            return std::future::pending().await;
        };
        let (result, interrupt) = pending.work.as_mut().await;
        Reply(result, interrupt)
    }

    pub(super) async fn finish(
        &mut self,
        reply: Reply,
        interrupt: &mut Interrupt,
    ) -> Result<Option<Opened>> {
        interrupt.finish_forwarding(&reply.1);
        let cancelled = self
            .pending
            .take()
            .is_none_or(|pending| pending.cancelled.load(Ordering::Relaxed));
        self.page = match reply.0? {
            Outcome::Open(opened) if cancelled => {
                let session = opened.info.session;
                after_close(Ok(()), opened.writer.close().await)?;
                Page::Cancelled(Some(session))
            }
            Outcome::Open(opened) => return Ok(Some(*opened)),
            Outcome::Cancelled(session) => Page::Cancelled(session),
            Outcome::Failed(reason) => Page::Failed(reason),
        };
        Ok(None)
    }

    pub(super) fn attach(&mut self, opened: Opened) -> Foreground {
        self.anchor = Anchor::Start;
        self.info = Some(opened.info);
        self.page = Page::Ready;
        opened.writer
    }

    pub(super) fn observe_mode(&mut self, session: SessionId, mode: PermissionMode) {
        if let Some(info) = &mut self.info
            && info.session == session
        {
            info.mode = mode;
        }
    }

    /// Signal-driven and error exits reconcile even if setup won a race
    /// with the exit key. Never retry an open whose outcome was uncertain.
    pub(super) async fn shutdown(&mut self, interrupt: &mut Interrupt) -> Result<()> {
        let Some(pending) = &mut self.pending else {
            return Ok(());
        };
        pending.stopping();
        let (outcome, setup) = loop {
            tokio::select! {
                result = pending.work.as_mut() => break result,
                () = interrupt.pressed() => pending.stopping(),
            }
        };
        if let Some(opened) = self.finish(Reply(outcome, setup), interrupt).await? {
            after_close(Ok(()), opened.writer.close().await)?;
        }
        Ok(())
    }

    pub(super) fn button(&self, ui: &mut Ui<'_, '_>, area: Rect, selected: bool) -> Rect {
        if self.options.is_none() {
            return area;
        }
        let [project, action] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(12)]).areas(area);
        let (control, label) = if self.info.is_some() {
            (Control::Info, " u Live info")
        } else {
            (Control::Start, " n Start")
        };
        ui.button(Id::Window, Id::Host(control), label, action, false);
        if selected && self.info.is_none() {
            let [name, resume] =
                Layout::horizontal([Constraint::Fill(1), Constraint::Length(11)]).areas(project);
            ui.button(
                Id::Window,
                Id::Host(Control::Resume),
                " R Resume",
                resume,
                false,
            );
            return name;
        }
        project
    }

    fn content(&self, project: &str) -> (&'static str, Vec<String>) {
        if let Some(resume) = &self.resume {
            match self.page {
                Page::Confirm => return ("Resume at current head?", resume.confirmation()),
                Page::Ready => {
                    return (
                        "Resumed at current head",
                        self.info
                            .as_ref()
                            .map_or_else(Vec::new, LiveSettings::lines),
                    );
                }
                Page::Cancelled(_) => {
                    return (
                        "Resume cancelled",
                        vec![
                            format!("Session {}", resume.session),
                            "A completed open can record recovery.".into(),
                            "No prompt was sent. Refresh to inspect history.".into(),
                        ],
                    );
                }
                Page::Failed(reason) => {
                    return (
                        "Unable to resume",
                        vec![
                            format!("Session {}", resume.session),
                            reason.into(),
                            "No prompt was sent.".into(),
                        ],
                    );
                }
                Page::Waiting | Page::Closed => {}
            }
        }
        match self.page {
            Page::Closed => ("", vec![]),
            Page::Confirm => (
                "Start a new session?",
                vec![
                    format!("Project {project}"),
                    "This creates a recording and opens a live writer.".into(),
                    "Configured helpers, services and hooks may start.".into(),
                    "Only an existing trust decision applies.".into(),
                    "Review the live settings before sending a prompt.".into(),
                ],
            ),
            Page::Waiting => {
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.cancelled.load(Ordering::Relaxed))
                {
                    (
                        "Cancelling setup",
                        vec!["Waiting for cleanup. No prompt will be sent.".into()],
                    )
                } else {
                    (
                        "Opening live session…",
                        vec!["Resolving settings, credentials and services.".into()],
                    )
                }
            }
            Page::Ready => (
                "Live session",
                self.info
                    .as_ref()
                    .map_or_else(Vec::new, LiveSettings::lines),
            ),
            Page::Cancelled(Some(session)) => (
                "Writer closed",
                vec![
                    format!("Session {session}"),
                    "The recording was created before cancellation.".into(),
                    "No prompt was sent.".into(),
                ],
            ),
            Page::Cancelled(None) => ("Start cancelled", vec!["No prompt was sent.".into()]),
            Page::Failed(reason) => (
                "Unable to start",
                vec![reason.into(), "No prompt was sent.".into()],
            ),
        }
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect, project: &str) {
        let (title, lines) = self.content(project);
        // The final row is padding. Only the painted row accepts clicks.
        let [heading, body, buttons, _] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        ui.tree.isolate(title, area);
        // Keep the distinguishing end of a long model ID and every limit
        // below it reachable, including on the smallest supported screen.
        let fields: Vec<_> = lines.iter().map(|text| safe(text)).collect();
        let mut rows = Vec::new();
        for (index, field) in fields.iter().enumerate() {
            for (byte, label) in wrap(field, body.width.saturating_sub(2)) {
                rows.push(((index, byte), label));
            }
        }
        let top = self.viewport.reflow(
            self.anchor,
            body.height,
            rows.iter().map(|&(offset, _)| offset),
        );
        let hint = if rows.len() > usize::from(body.height) {
            "  ·  PgUp / PgDn"
        } else {
            ""
        };
        ui.text(heading, &format!("  {title}{hint}"), ui.palette.accent);
        let details = Id::Host(Control::Details);
        ui.tree.add(
            Id::Dialog,
            Node::new(details.clone(), Role::Document, title, body).bind(NAVIGATION, false),
        );
        for (((index, byte), label), row) in rows.into_iter().skip(top).zip(body.rows()) {
            ui.text(row, &format!("  {label}"), ui.palette.body);
            ui.tree.add(
                details.clone(),
                Node::new(
                    Id::Host(Control::Field(index, byte)),
                    Role::Status,
                    label,
                    row,
                ),
            );
        }
        let [primary, back, quit] = Layout::horizontal([
            Constraint::Length(20),
            Constraint::Length(18),
            Constraint::Fill(1),
        ])
        .areas(buttons);
        let compose = matches!(self.page, Page::Ready);
        let confirm = matches!(self.page, Page::Confirm);
        if compose {
            ui.button(
                Id::Dialog,
                Id::Host(Control::Compose),
                " l Compose",
                primary,
                true,
            );
        } else if confirm {
            ui.button(
                Id::Dialog,
                Id::Host(Control::Confirm),
                if self.resume.is_some() {
                    " Enter Resume"
                } else {
                    " Enter Start"
                },
                primary,
                true,
            );
        }
        let label = if confirm || self.pending.is_some() {
            " Esc Cancel"
        } else {
            " Esc Browse"
        };
        ui.button(
            Id::Dialog,
            Id::Host(Control::Dismiss),
            label,
            back,
            !compose && !confirm,
        );
        ui.button(Id::Dialog, Id::Quit, " q Quit", quit, false);
    }
}
