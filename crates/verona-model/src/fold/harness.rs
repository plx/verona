//! A session for the retry, rewind, and fold tests, built and applied one
//! event at a time, as the transition tests build theirs.

use serde_json::Map;
use uuid::Uuid;

use crate::apply::{AnyEvent, ApplyError, Payload, SCHEMA_VERSION};
use crate::control::ApprovalMode;
use crate::cut::ProtocolRules;
use crate::entry::{ContextEntry, EntryBody};
use crate::epoch::{Epoch, EpochReason};
use crate::event::{JournalEvent, SessionEvent};
use crate::id::{
    AttemptId, EntryId, Id, IdGen, ObjectRef, PolicyId, ProjectionId, ProtocolGroupId, RevisionId,
    Seq, SequentialIdGen, SessionId,
};
use crate::outcome::{Elided, Outcome, Projection, Rung};
use crate::proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict};
use crate::refs::{ActorRef, EventRef, SourceRef, Timestamp};
use crate::revision::{Trigger, TriggerKind};
use crate::scope::{ClosureDisposition, Declaration, Scope, ScopeDraft};
use crate::state::SessionState;
use crate::transition::{
    Append, ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, append, enter, finish,
};

pub(crate) fn id<T: Id>(n: u128) -> T {
    T::from_uuid(Uuid::from_u128(n))
}

pub(crate) fn ses() -> SessionId {
    id(1)
}

pub(crate) fn obj(name: &str) -> ObjectRef {
    ObjectRef::of(name.as_bytes())
}

pub(crate) fn model() -> ActorRef {
    ActorRef::Model {
        invocation_id: None,
    }
}

/// A provider rule for tests: a group is complete when it has two members,
/// or when a scope result follows its first member.
pub(crate) struct Rules;

impl ProtocolRules for Rules {
    fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
        let in_group = |e: &&&ContextEntry| crate::cut::protocol_group(e) == Some(group);
        let Some(first) = sequence.iter().position(|e| in_group(&e)) else {
            return false;
        };
        sequence.iter().filter(in_group).count() >= 2
            || sequence[first..]
                .iter()
                .any(|e| matches!(e.body, EntryBody::ScopeResult { .. }))
    }
}

/// The attempt a live entry's result stands for, if it is a result.
pub(crate) fn result_of(entry: &ContextEntry) -> Option<AttemptId> {
    match entry.body {
        EntryBody::ScopeResult {
            represented_attempt_id,
            ..
        } => Some(represented_attempt_id),
        _ => None,
    }
}

pub(crate) struct Session {
    pub(crate) state: SessionState,
    pub(crate) events: Vec<AnyEvent>,
    pub(crate) ids: SequentialIdGen,
}

impl Session {
    pub(crate) fn new() -> Self {
        let mut session = Self {
            state: SessionState::default(),
            events: Vec::new(),
            ids: SequentialIdGen::new(),
        };
        let epoch_id = session.ids.next_id();
        let at = session.next_at();
        session
            .commit(Payload::EpochStarted(Epoch {
                id: epoch_id,
                session_id: ses(),
                preamble_ref: obj("preamble"),
                reason: EpochReason::SessionStart,
                rebuilt_from: None,
                defined_by: at,
            }))
            .unwrap();
        session
    }

    fn seq(&self) -> u64 {
        u64::try_from(self.events.len()).unwrap() + 1
    }

    pub(crate) fn next_at(&self) -> EventRef {
        EventRef {
            session_id: ses(),
            event_id: id(0xE000 + u128::from(self.seq())),
        }
    }

    pub(crate) fn commit(&mut self, data: Payload) -> Result<EventRef, ApplyError> {
        let seq = self.seq();
        let event = JournalEvent::Known(SessionEvent {
            id: id(0xE000 + u128::from(seq)),
            session_id: ses(),
            seq: Seq::new(seq),
            recorded_at: Timestamp::from_millis(1_765_400_000_000_i64.saturating_add_unsigned(seq)),
            occurred_at: None,
            kind: data.kind(),
            schema_version: SCHEMA_VERSION,
            actor: ActorRef::Harness,
            caused_by: Vec::new(),
            attribution: None,
            command_id: None,
            data,
            unknown_fields: Map::new(),
        });
        let at = event.event_ref();
        self.state.apply(&event)?;
        self.events.push(event);
        Ok(at)
    }

    pub(crate) fn commit_transition(&mut self, transition: ContextTransition) -> ContextTransition {
        self.commit(Payload::ContextTransitionCommitted(Box::new(
            transition.clone(),
        )))
        .unwrap();
        transition
    }

    /// Commits a transition the builder did not validate, and returns the
    /// reducer's refusal.
    pub(crate) fn refuse(&mut self, transition: ContextTransition) -> ApplyError {
        let before = self.state.clone();
        let err = self
            .commit(Payload::ContextTransitionCommitted(Box::new(transition)))
            .unwrap_err();
        assert_eq!(self.state, before, "a refused transition changes nothing");
        err
    }

    pub(crate) fn head(&self) -> Option<RevisionId> {
        self.state.head_revision_id
    }

    pub(crate) fn stack(&self) -> Vec<AttemptId> {
        self.state.context.stack().unwrap().attempt_ids()
    }

    pub(crate) fn live(&self) -> Vec<EntryId> {
        self.state.context.head().unwrap().ids()
    }

    pub(crate) fn live_entries(&self) -> Vec<ContextEntry> {
        self.state
            .context
            .head()
            .unwrap()
            .entries()
            .into_iter()
            .cloned()
            .collect()
    }

    pub(crate) fn content(&self, name: &str) -> NewEntry {
        NewEntry::new(
            self.ids.next_id(),
            EntryBody::Content {
                content_ref: obj(name),
                source_refs: vec![SourceRef::Object { object: obj(name) }],
                origin_attempt_id: None,
                protocol_group_id: None,
            },
        )
    }

    pub(crate) fn grouped(&self, name: &str, group: ProtocolGroupId) -> NewEntry {
        let mut entry = self.content(name);
        if let EntryBody::Content {
            protocol_group_id, ..
        } = &mut entry.body
        {
            *protocol_group_id = Some(group);
        }
        entry
    }

    pub(crate) fn scope_draft(&self, goal: &str, declared: Declaration) -> ScopeDraft {
        ScopeDraft {
            id: self.ids.next_id(),
            goal_ref: obj(goal),
            goal_brief_ref: None,
            outcome_contract_ref: None,
            signal_hints: Vec::new(),
            goal_authority: model(),
            declared,
            revises: None,
            template_ref: None,
            defined_by: self.next_at(),
        }
    }

    pub(crate) fn accept(
        &self,
        kind: ProposalKind,
        attempt_id: Option<AttemptId>,
    ) -> LifecycleDecision {
        let at = self.next_at();
        let proposal = Proposal {
            id: self.ids.next_id(),
            kind,
            proposed_by: model(),
            surface: ProposalSurface::Host,
            attempt_id,
            body_ref: obj("proposal body"),
            informed_by: None,
            defined_by: at,
        };
        let verdict = Verdict {
            proposal_id: proposal.id,
            mode: ApprovalMode::AcceptAll,
            decided_by: ActorRef::Harness,
            policy_id: PolicyId::new("approval.accept_all", 1).unwrap(),
            decision: Decision::Accept,
            reason_ref: None,
            defined_by: at,
        };
        LifecycleDecision::Embedded {
            proposal: Box::new(proposal),
            verdict: Box::new(verdict),
        }
    }

    pub(crate) fn trigger(&self, kind: TriggerKind) -> Trigger {
        Trigger {
            kind,
            evidence: vec![self.next_at()],
        }
    }

    pub(crate) fn projection(&self, rung: Rung) -> Projection {
        Projection {
            id: self.ids.next_id(),
            rung,
            content_ref: Some(obj("result")),
            selected_entries: Vec::new(),
            stated_facts: Vec::new(),
            elided: Elided::default(),
            authored_by: model(),
            first_hand: true,
            defined_by: self.next_at(),
        }
    }

    pub(crate) fn outcome_with(
        &self,
        attempt_id: AttemptId,
        projections: Vec<Projection>,
    ) -> Outcome {
        Outcome {
            id: self.ids.next_id(),
            attempt_id,
            narrative_ref: Some(obj("narrative")),
            structured_ref: None,
            projections,
            exports: Vec::new(),
            notes: Vec::new(),
            source_refs: Vec::new(),
            signal_id: None,
            contract_check: None,
            template_ref: None,
            defined_by: self.next_at(),
        }
    }

    pub(crate) fn outcome(&self, attempt_id: AttemptId) -> (Outcome, ProjectionId) {
        let projection = self.projection(Rung::RESULT);
        let projection_id = projection.id;
        (
            self.outcome_with(attempt_id, vec![projection]),
            projection_id,
        )
    }

    /// Appends the entries.
    pub(crate) fn append(&mut self, added: Vec<NewEntry>) -> Vec<EntryId> {
        let ids = added.iter().map(|e| e.id).collect();
        let command = Append {
            expected_head: self.head(),
            revision_id: self.ids.next_id(),
            added,
            defined_by: self.next_at(),
        };
        let t = append(&self.state, command).unwrap();
        self.commit_transition(t);
        ids
    }

    /// Appends `n` content entries and returns their ids.
    pub(crate) fn work(&mut self, n: usize) -> Vec<EntryId> {
        let added = (0..n).map(|_| self.content("work")).collect();
        self.append(added)
    }

    pub(crate) fn enter(&mut self, goal: &str) -> AttemptId {
        let command = Enter {
            expected_head: self.head(),
            revision_id: self.ids.next_id(),
            scope: Scope::new(self.scope_draft(goal, Declaration::Upfront)),
            attempt_id: self.ids.next_id(),
            marker_id: self.ids.next_id(),
            initial: vec![self.content("goal brief")],
            decision: self.accept(ProposalKind::Enter, None),
            trigger: None,
            defined_by: self.next_at(),
        };
        let attempt = command.attempt_id;
        let t = enter(&self.state, command).unwrap();
        self.commit_transition(t);
        attempt
    }

    pub(crate) fn finish(&mut self, disposition: ClosureDisposition) -> ContextTransition {
        let top = *self.stack().last().unwrap();
        let (outcome, projection_id) = self.outcome(top);
        let command = Finish {
            expected_head: self.head(),
            revision_id: self.ids.next_id(),
            disposition,
            reason_ref: None,
            outcome,
            projection_id,
            result_entry_id: self.ids.next_id(),
            operations: Vec::new(),
            decision: self.accept(ProposalKind::Finish, Some(top)),
            trigger: None,
            defined_by: self.next_at(),
        };
        let t = finish(&self.state, command, &Rules, &self.ids).unwrap();
        self.commit_transition(t)
    }

    pub(crate) fn replay(&self) -> SessionState {
        let json: Vec<String> = self
            .events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        let events: Vec<AnyEvent> = json
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(events.iter().all(|e| matches!(e, JournalEvent::Known(_))));
        SessionState::replay(&events).unwrap()
    }
}
