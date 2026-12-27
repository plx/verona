//! Detached child sessions and replayable cross-session delivery (#283).
//!
//! Each writer commits only its own facts. The sender persists the immutable
//! message first, and a retry delivers its original ID and causal reference.

use super::{Engine, RunState, SessionHandle, invalid, lock, storage};
use crate::{
    api::{SessionReader, transcript::read_object},
    session::{EventDraft, Session, SessionEnv},
};
mod outcome;
#[cfg(test)]
mod tests;
pub use outcome::{ChildResult, ChildStatus};

use crate::{controls::ModelOverride, roles::use_model_id};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
    sync::Arc,
};
use verona_commands::agent::{Agent, AgentName};
use verona_config::schema::BUDGETS;
use verona_content::item::{Item, Role};
use verona_context::tool_search;
use verona_model::{
    apply::Payload,
    id::{MessageId, Seq, SessionId},
    message::{MessageReceived, MessageSent},
    refs::{ActorRef, EventRef},
    session::{SessionChildOf, SessionChildStarted},
    state::{InboxMessage, SentMessage, SessionState},
};
use verona_protocol::{
    command::{ClientCommand, Command},
    event::ErrorInfo,
};
use verona_store::objects::ObjectStore;
use verona_tools::registry::ToolRegistry;
use verona_types::{PermissionMode, RoleId};

/// Maximum nested depth and immediate children in a project engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildLimits {
    /// Maximum depth below a root session. Zero disables spawning.
    pub max_depth: usize,
    /// Maximum distinct children reserved by each parent, across restarts.
    pub max_children: usize,
}

impl Default for ChildLimits {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_children: 8,
        }
    }
}

/// Model role selected for a child session, including a named agent's optional pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChildRole {
    /// Role requested when preparing each model invocation. Defaults to `child`.
    pub role: RoleId,
    /// Optional agent-specific pin that takes precedence over the parent's pin for this role.
    pub model: Option<ModelOverride>,
    /// Inherit the parent's current per-role model pins. Defaults to true.
    pub inherit_overrides: bool,
}

impl Default for ChildRole {
    fn default() -> Self {
        Self {
            role: "child".into(),
            model: None,
            inherit_overrides: true,
        }
    }
}

pub(super) struct Reservation {
    pub(super) task: SentMessage,
    pub(super) parent: SessionChildOf,
    pub(super) initial: InitialTask,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Profile {
    pub name: ProfileName,
    pub prompt: String,
    pub reference: verona_prompt::template::TemplateRef,
    pub tools: Option<BTreeSet<String>>,
}

impl Profile {
    /// The profile a new child records for `agent`.
    pub(super) fn of(agent: &Agent) -> Self {
        Self {
            name: ProfileName::Agent(agent.name.clone()),
            prompt: agent.prompt.clone(),
            reference: agent.reference.clone(),
            tools: agent.metadata.tools.clone(),
        }
    }
}

/// The tools that `agent` limits a new child to: the ones on its list, and the
/// two for loading a deferred tool if the list only leaves them out (#1330).
///
/// One that the agent denies stays out (#1328). The child's task records the
/// limit, so the denial also holds for the child's own children. `host` has the
/// host's tools. One of those with the same name stays out too.
pub(super) fn limit(agent: &Agent, host: &ToolRegistry) -> Option<BTreeSet<String>> {
    let mut tools = agent.metadata.tools.clone()?;
    let loaders = tool_search::NAMES.into_iter();
    let added = loaders.filter(|name| !agent.denied_tools.contains(*name) && !host.contains(name));
    tools.extend(added.map(str::to_owned));
    Some(tools)
}

/// The agent name a child's task records, as a bare JSON string.
///
/// Every new profile is built from an [`AgentName`]. Before #775,
/// `EngineBuilder::with_child_tools` accepted an agent with any name,
/// including `""`, and before #1262 an agent's file name could hold a control
/// character, so a journal can hold a name that is not an `AgentName`.
/// [`Self::recorded`] reads such a name as it was written, so the session
/// replays and the name re-encodes unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProfileName {
    /// A valid agent name, which every new profile has.
    Agent(AgentName),
    /// Recorded text that is not a valid agent name.
    Recorded(String),
}

impl ProfileName {
    /// The lenient path for a name read from a journal: a valid name becomes
    /// an [`AgentName`], and any other text is kept as it was.
    fn recorded(text: String) -> Self {
        match AgentName::try_from(text.as_str()) {
            Ok(name) => Self::Agent(name),
            Err(_) => Self::Recorded(text),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Agent(name) => name.as_str(),
            Self::Recorded(text) => text,
        }
    }
}

impl Serialize for ProfileName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProfileName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::recorded)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct Policy {
    profile: Option<Profile>,
    tools: Option<BTreeSet<String>>,
}

#[derive(Default, Deserialize)]
struct PolicyEnvelope {
    #[serde(default)]
    parent_mode: Option<PermissionMode>,
    #[serde(default)]
    verona_child_tools: Policy,
}

// Retrying reads the original task, authority, and model pins even if the
// parent has changed its selected scope or model since reserving the child.
#[derive(Serialize, Deserialize)]
pub(super) struct InitialTask {
    #[serde(flatten)]
    item: Item,
    pub(super) parent_mode: PermissionMode,
    #[serde(default)]
    pub(super) allowance: crate::budgets::Quota,
    // A reservation created before child role support retains its legacy loop role.
    #[serde(default)]
    pub(super) selection: Option<ChildRole>,
    #[serde(default)]
    pub(super) overrides: BTreeMap<RoleId, ModelOverride>,
    #[serde(default)]
    verona_child_tools: Policy,
    parent_attempt: Option<verona_model::id::AttemptId>,
}

impl InitialTask {
    /// The tools that the child is limited to.
    pub(super) fn tools(&self) -> Option<&BTreeSet<String>> {
        self.verona_child_tools.tools.as_ref()
    }
}

impl SessionHandle {
    /// Run a short journal operation on the current single writer, even when
    /// a model or tool is waiting. A racing turn completion drops its command
    /// before running it or acknowledges it after the closure has finished.
    /// An idle writer runs it on a blocking thread, and a running writer in
    /// its turn.
    pub(super) async fn with_writer<T: Send + 'static>(
        &self,
        f: impl Fn(&mut Session) -> Result<T, ErrorInfo> + Send + Sync + 'static,
    ) -> Result<T, ErrorInfo> {
        let f = Arc::new(f);
        loop {
            let phase = self.inner.phase.subscribe();
            let task = Arc::clone(&f);
            let (mut phase, next) = self
                .idle(move |handle| {
                    let mut phase = phase;
                    let mut writer = handle.inner.writer.blocking_lock();
                    let next = if let Some(agent) = writer.as_mut() {
                        ControlFlow::Break(task(agent.session_mut()))
                    } else {
                        match &*phase.borrow_and_update() {
                            RunState::Running(steering) => ControlFlow::Continue(steering.clone()),
                            RunState::Idle(_) => {
                                ControlFlow::Break(Err(invalid("session writer has stopped")))
                            }
                        }
                    };
                    (phase, next)
                })
                .await?;
            let steering = match next {
                ControlFlow::Continue(steering) => steering,
                ControlFlow::Break(result) => return result,
            };
            let task = Arc::clone(&f);
            if let Ok(result) = steering.with_writer(move |s| task(s)).await {
                return result;
            }
            #[expect(
                clippy::map_err_ignore,
                reason = "a watch fails only when its sender is gone, which the message says"
            )]
            phase
                .changed()
                .await
                .map_err(|_| invalid("session writer closed"))?;
        }
    }

    fn run_pending_child(&self, task: MessageId) {
        let mut writer = self.inner.writer.blocking_lock();
        if self
            .inner
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        if matches!(*self.inner.phase.borrow(), RunState::Idle(Ok(None)))
            && let Some(agent) = writer.take_if(|a| {
                let state = a.session().state();
                state
                    .inbox
                    .get(task)
                    .is_some_and(|m| m.presented_in.is_empty())
                    && !state
                        .outbox
                        .messages()
                        .any(|m| m.sent.in_reply_to == Some(task))
            })
        {
            self.launch(agent);
        }
    }
}

fn sent(
    s: &Session,
    id: MessageId,
    target: SessionId,
    text: &str,
    reply: Option<MessageId>,
) -> Result<MessageSent, ErrorInfo> {
    Ok(MessageSent {
        message_id: id,
        target_session_id: target,
        target_attempt_id: None,
        in_reply_to: reply,
        content_ref: s.put_json(&Item::text(Role::User, text)).map_err(storage)?,
    })
}

fn publish(
    s: &mut Session,
    message: MessageSent,
    cause: Option<EventRef>,
) -> Result<SentMessage, ErrorInfo> {
    if let Some(old) = s.state().outbox.get(message.message_id) {
        if old.sent != message {
            return Err(invalid(
                "message ID was already used for different content or routing",
            ));
        }
        return Ok(old.clone());
    }
    let mut draft = EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        Payload::MessageSent(message.clone()),
    );
    draft.caused_by.extend(cause);
    let at = s.commit(vec![draft]).map_err(storage)?[0];
    Ok(SentMessage {
        sent: message,
        sent_by: at,
    })
}

pub(super) fn receive(s: &mut Session, message: &SentMessage) -> Result<MessageId, ErrorInfo> {
    let m = &message.sent;
    if m.target_session_id != s.id() {
        return Err(invalid("message targets another session"));
    }
    let received = MessageReceived {
        message_id: m.message_id,
        target_session_id: m.target_session_id,
        from: ActorRef::Session {
            session_id: message.sent_by.session_id,
        },
        target_attempt_id: m.target_attempt_id,
        origin: Some(message.sent_by),
        in_reply_to: m.in_reply_to,
        content_ref: m.content_ref,
    };
    if let Some(prior) = s.state().inbox.get(m.message_id) {
        if prior.received != received {
            return Err(invalid("received ID has a different origin or payload"));
        }
    } else {
        s.commit(vec![
            EventDraft::new(
                s.next_id(),
                received.from.clone(),
                Payload::MessageReceived(received),
            )
            .caused_by(message.sent_by),
        ])
        .map_err(storage)?;
    }
    Ok(m.message_id)
}

fn saved_reservation(s: &Session, prior: &SentMessage) -> Result<Reservation, ErrorInfo> {
    let child = prior.sent.target_session_id;
    let (_, cause) = s
        .state()
        .session
        .children
        .get(&child)
        .ok_or_else(|| invalid("message ID did not reserve a child"))?;
    let recorded: InitialTask = read_object(s.store(), prior.sent.content_ref).map_err(storage)?;
    Ok(Reservation {
        task: prior.clone(),
        parent: SessionChildOf {
            parent_session_id: s.id(),
            parent_attempt_id: recorded.parent_attempt,
            cause: *cause,
        },
        initial: recorded,
    })
}

fn existing_reservation(
    s: &Session,
    prior: &SentMessage,
    task: &str,
    selection: &ChildRole,
    profile: Option<&Profile>,
) -> Result<Reservation, ErrorInfo> {
    let saved = saved_reservation(s, prior)?;
    let recorded = &saved.initial;
    if recorded.item != Item::text(Role::User, task)
        || prior.sent.in_reply_to.is_some()
        || recorded
            .verona_child_tools
            .profile
            .as_ref()
            .map(|p| &p.name)
            != profile.map(|p| &p.name)
        || recorded.selection.as_ref().unwrap_or(&ChildRole::default()) != selection
    {
        return Err(invalid("task ID already refers to a different task"));
    }
    Ok(saved)
}

fn reserve(
    s: &mut Session,
    task_id: MessageId,
    task: &str,
    selection: &ChildRole,
    profile: Option<&Profile>,
    tools: Option<BTreeSet<String>>,
    limits: ChildLimits,
) -> Result<Reservation, ErrorInfo> {
    if let Some(prior) = s.state().outbox.get(task_id) {
        return existing_reservation(s, prior, task, selection, profile);
    }
    if s.state().session.children.len() >= limits.max_children {
        return Err(invalid("child-session fan-out limit reached"));
    }
    let mut ancestry = BTreeSet::from([s.id()]);
    let mut parent = s.state().session.parent;
    while let Some(link) = parent {
        if !ancestry.insert(link.parent_session_id) {
            return Err(invalid("cycle in child-session parent links"));
        }
        parent = SessionReader::open(s.env(), link.parent_session_id)
            .and_then(|r| r.state())
            .map_err(storage)?
            .session
            .parent;
    }
    if ancestry.len() > limits.max_depth {
        return Err(invalid("child-session depth limit reached"));
    }
    let child = s.next_id();
    let spawn = EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        Payload::SessionChildStarted(SessionChildStarted {
            child_session_id: child,
            attempt_id: None,
        }),
    );
    let cause = s.event_ref(spawn.id);
    let settings = s.settings().map_err(storage)?;
    let initial = InitialTask {
        item: Item::text(Role::User, task),
        parent_mode: settings.permission_mode,
        selection: Some(selection.clone()),
        verona_child_tools: Policy {
            profile: profile.cloned(),
            tools: intersect_tools(child_policy(s).map_err(storage)?.tools, tools),
        },
        overrides: if selection.inherit_overrides {
            settings.overrides
        } else {
            BTreeMap::new()
        },
        allowance: crate::budgets::Limits::parse(settings.ambient.get(BUDGETS.name))
            .map_err(storage)?
            .child,
        parent_attempt: s
            .state()
            .context
            .stack()
            .map_err(storage)?
            .top()
            .map(|a| a.attempt_id),
    };
    let message = MessageSent {
        message_id: task_id,
        target_session_id: child,
        target_attempt_id: None,
        in_reply_to: None,
        content_ref: s.put_json(&initial).map_err(storage)?,
    };
    let start = EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        Payload::MessageSent(message.clone()),
    )
    .caused_by(cause);
    let rows = s.commit(vec![spawn, start]).map_err(storage)?;
    Ok(Reservation {
        task: SentMessage {
            sent: message,
            sent_by: rows[1],
        },
        parent: SessionChildOf {
            parent_session_id: s.id(),
            parent_attempt_id: initial.parent_attempt,
            cause,
        },
        initial,
    })
}

fn intersect_tools(
    parent: Option<BTreeSet<String>>,
    profile: Option<BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    match (parent, profile) {
        (Some(mut bound), Some(profile)) => {
            bound.retain(|name| profile.contains(name));
            Some(bound)
        }
        (parent, profile) => parent.or(profile),
    }
}

fn initial_message(state: &SessionState) -> Option<&InboxMessage> {
    let parent = state.session.parent?;
    state
        .inbox
        .messages()
        .filter(|msg| {
            msg.received.from
                == ActorRef::Session {
                    session_id: parent.parent_session_id,
                }
        })
        .min_by_key(|msg| msg.received_seq)
}

fn initial_policy(
    state: &SessionState,
    store: &dyn ObjectStore,
) -> Result<PolicyEnvelope, crate::controls::SettingsError> {
    Ok(initial_message(state)
        .map(|m| crate::controls::read_stored_object(store, m.received.content_ref))
        .transpose()?
        .unwrap_or_default())
}

pub(crate) fn child_permission_ceiling(
    s: &Session,
) -> Result<Option<PermissionMode>, crate::controls::SettingsError> {
    recorded_child_ceiling(s.state(), s.store())
}

pub(crate) fn recorded_child_ceiling(
    state: &SessionState,
    store: &dyn ObjectStore,
) -> Result<Option<PermissionMode>, crate::controls::SettingsError> {
    Ok(initial_policy(state, store)?.parent_mode)
}

pub(crate) fn child_policy(s: &Session) -> Result<Policy, crate::controls::SettingsError> {
    Ok(initial_policy(s.state(), s.store())?.verona_child_tools)
}

impl Policy {
    pub(crate) fn allows(&self, name: &str) -> bool {
        self.tools.as_ref().is_none_or(|tools| tools.contains(name))
    }
}

/// Apply the task's recorded tool ceiling to both declarations and dispatch.
/// This also restores restrictions when the host reopens an existing child.
pub(crate) fn apply_child_profile(task: Policy, s: &Session, setup: &mut crate::r#loop::LoopSetup) {
    if let Some(mut tools) = task.tools {
        let registry = Arc::make_mut(&mut setup.tools);
        for name in registry
            .names()
            .filter(|name| !tools.contains(*name))
            .map(str::to_owned)
            .collect::<Vec<_>>()
        {
            registry.unregister(&name);
        }
        // A listed tool can be deferred. The child then loads it with the two
        // tools that `limit` adds. They reach only the definitions that stay
        // deferred, so no tool that the list leaves out (#1330). A new child
        // without a deferred tool gets one only if its agent lists it. A
        // recorded preamble says which of them the child has, because a limit
        // from before #1328 can lack them.
        let deferred = setup.preamble.deferred_tools().definitions();
        let deferred = deferred
            .iter()
            .any(|tool| tools.contains(tool.name.as_str()));
        let listed = task.profile.as_ref().and_then(|p| p.tools.as_ref());
        for name in tool_search::NAMES {
            if tool_search::installed(&setup.preamble.base, name) {
                if s.epoch().is_some() {
                    tools.insert(name.to_owned());
                } else if !deferred && !listed.is_some_and(|listed| listed.contains(name)) {
                    tools.remove(name);
                }
            }
        }
        setup.preamble.retain_tools(|name| tools.contains(name));
        // A recorded preamble keeps its bytes.
        if s.epoch().is_none() {
            setup.preamble.retain_guidance();
        }
    }
    if let Some(profile) = task.profile
        && s.epoch().is_none()
    {
        setup
            .preamble
            .base
            .system
            .push(verona_provider::request::SystemBlock::new(
                format!(
                    "agent:{}@{}",
                    profile.name.as_str(),
                    profile.reference.digest
                ),
                profile.prompt,
            ));
    }
}

/// Freeze the original turn result on its writer before reporting it idle.
/// The durable outbox can then deliver the same result even if the host
/// disconnects before it joins the child.
pub(super) fn finish_turn(
    s: &mut Session,
    run: &Result<Option<crate::r#loop::RunOutcome>, ErrorInfo>,
) -> Result<(), ErrorInfo> {
    let Some(parent) = s.state().session.parent else {
        return Ok(());
    };
    let initial = initial_message(s.state())
        .ok_or_else(|| invalid("child session has no initial parent task"))?;
    outcome::reply(
        s,
        parent.parent_session_id,
        initial.received.message_id,
        run,
    )?;
    Ok(())
}

/// A child task and its ordinary session handle. Joining delivers its outcome
/// into the parent's inbox. The parent presents it at the next legal boundary.
#[derive(Debug, Clone)]
pub struct ChildSession {
    parent: SessionHandle,
    child: SessionHandle,
    task: MessageId,
}

impl Engine {
    /// Starts a child in the `child` role from the supplied task text. The child has its own journal
    /// and sees only the explicit task and its ordinary project preamble. Retry
    /// with the same stable task ID to reopen the same child after a crash.
    ///
    /// # Errors
    ///
    /// Returns a rejection for invalid parentage, a depth or fan-out cap,
    /// conflicting task IDs, another active writer, or a storage failure.
    pub async fn spawn_child(
        &self,
        parent: &SessionHandle,
        task: MessageId,
        text: impl Into<String>,
    ) -> Result<ChildSession, ErrorInfo> {
        self.spawn_child_with_role(parent, task, text, ChildRole::default())
            .await
    }

    /// Starts a child with the requested role and optional agent-specific model pin.
    /// The reservation freezes the parent's eligible overrides. Its task ID is reusable
    /// with the same text and selection even after either session's controls change.
    ///
    /// # Errors
    ///
    /// As for [`Self::spawn_child`], including reuse of a task ID with another selection.
    pub async fn spawn_child_with_role(
        &self,
        parent: &SessionHandle,
        task: MessageId,
        text: impl Into<String>,
        selection: ChildRole,
    ) -> Result<ChildSession, ErrorInfo> {
        self.spawn_profile(parent, task, text.into(), selection, None)
            .await
    }

    pub(super) async fn spawn_profile(
        &self,
        parent: &SessionHandle,
        task: MessageId,
        text: String,
        selection: ChildRole,
        agent: Option<&Agent>,
    ) -> Result<ChildSession, ErrorInfo> {
        if !lock(&self.sessions)
            .get(&parent.id())
            .is_some_and(|p| p.ptr_eq(&Arc::downgrade(&parent.inner)))
        {
            return Err(invalid("parent belongs to another engine"));
        }
        let limits = self.builder.child_limits;
        let profile = agent.map(Profile::of);
        let tools = agent.and_then(|agent| limit(agent, &self.builder.setup.tools));
        let reserved = parent
            .with_writer(move |s| {
                let (profile, tools) = (profile.as_ref(), tools.clone());
                reserve(s, task, &text, &selection, profile, tools, limits)
            })
            .await?;
        let child = self.open_child(parent, reserved).await?;
        child
            .idle(move |child| child.run_pending_child(task))
            .await?;
        Ok(ChildSession {
            parent: parent.clone(),
            child,
            task,
        })
    }

    pub(super) async fn child_for_task(
        &self,
        parent: &SessionHandle,
        task: MessageId,
    ) -> Result<ChildSession, ErrorInfo> {
        let reserved = parent
            .with_writer(move |s| {
                let sent = s
                    .state()
                    .outbox
                    .get(task)
                    .ok_or_else(|| invalid("unknown child task in this parent session"))?;
                saved_reservation(s, sent)
            })
            .await?;
        let child = self.open_child(parent, reserved).await?;
        child
            .idle(move |child| child.run_pending_child(task))
            .await?;
        Ok(ChildSession {
            parent: parent.clone(),
            child,
            task,
        })
    }

    // Like `Engine::open`, this replays or creates a session on a blocking thread.
    async fn open_child(
        &self,
        parent: &SessionHandle,
        mut reservation: Reservation,
    ) -> Result<SessionHandle, ErrorInfo> {
        // A parent from before #1490 can have an alias here. The child looks
        // the choice up in the current catalog, so give it the model's id in
        // the catalog that the parent runs on.
        for pin in reservation.initial.overrides.values_mut() {
            use_model_id(&parent.inner.catalog.0, &pin.provider, &mut pin.model);
        }
        self.offload(move |engine| engine.open_child_inner(&reservation))
            .await
    }

    fn open_child_inner(&self, reservation: &Reservation) -> Result<SessionHandle, ErrorInfo> {
        crate::api::assert_blocking_allowed();
        let id = reservation.task.sent.target_session_id;
        let env = SessionEnv::for_project(&self.builder.store);
        self.ensure_running()?;
        if env.journal.head(&id).map_err(storage)? != Seq::ZERO {
            let state = SessionReader::open(&env, id)
                .and_then(|r| r.state())
                .map_err(storage)?;
            if state.session.parent != Some(reservation.parent)
                || state.inbox.get(reservation.task.sent.message_id).is_none()
            {
                return Err(invalid("existing session has another creation cause"));
            }
            if let Some(handle) = self.active(id) {
                return Ok(handle);
            }
            return self.open_inner(
                &ClientCommand::new(
                    format!("child-resume/{id}"),
                    Command::ResumeSession { session: id },
                ),
                None,
            );
        }
        let create = ClientCommand::new(
            format!("child-create/{id}"),
            Command::StartSession {
                cwd: None,
                controls: vec![],
            },
        );
        let (agent, lease) = self.create(&env, &create, Some(reservation), None)?;
        Ok(self.attach(agent, lease))
    }
}

impl ChildSession {
    /// Ordinary handle for approvals, event streaming and explicit child turns.
    #[must_use]
    pub const fn handle(&self) -> &SessionHandle {
        &self.child
    }

    /// Sends a message between this parent and its child. A sender other than
    /// these two sessions is rejected. A message arriving in flight is queued;
    /// an idle recipient sees it with its next turn.
    ///
    /// # Errors
    ///
    /// A conflicting message ID, an unrelated sender, or a journal failure.
    pub async fn send(
        &self,
        sender: SessionId,
        id: MessageId,
        text: impl Into<String>,
    ) -> Result<MessageId, ErrorInfo> {
        let (from, to) = if sender == self.parent.id() {
            (&self.parent, &self.child)
        } else if sender == self.child.id() {
            (&self.child, &self.parent)
        } else {
            return Err(invalid("sender is outside this child relationship"));
        };
        let target = to.id();
        let text = text.into();
        let saved = from
            .with_writer(move |s| {
                let message = sent(
                    s,
                    id,
                    target,
                    &format!("Message from session {}\n{text}", s.id()),
                    None,
                )?;
                publish(s, message, None)
            })
            .await?;
        to.with_writer(move |s| receive(s, &saved)).await
    }

    /// Waits for the child to become idle and sends its result to the parent.
    /// Repeated joins, including after reopen, redeliver the same message. A
    /// failed or interrupted child reports its status to the parent as well.
    ///
    /// # Errors
    ///
    /// When the outcome cannot be read or its message cannot be committed.
    pub async fn join(&self) -> Result<ChildResult, ErrorInfo> {
        self.join_until(std::future::pending())
            .await?
            .ok_or_else(|| invalid("child wait was cancelled"))
    }

    // A cancelled child_wait (#226) releases the parent without stopping
    // a detached child. Once reply delivery starts it must run to completion.
    pub(super) async fn join_until(
        &self,
        cancelled: impl Future<Output = ()> + Send,
    ) -> Result<Option<ChildResult>, ErrorInfo> {
        let task = self.task;
        let saved = self
            .child
            .with_writer(move |s| outcome::recorded(s, task))
            .await?;
        let (reply, result) = if let Some(saved) = saved {
            saved
        } else {
            let run = tokio::select! {
                biased;
                () = cancelled => return Ok(None),
                run = self.child.wait_idle() => run,
            };
            let target = self.parent.id();
            self.child
                .with_writer(move |s| outcome::reply(s, target, task, &run))
                .await?
        };
        self.parent.with_writer(move |s| receive(s, &reply)).await?;
        Ok(Some(result))
    }
}
