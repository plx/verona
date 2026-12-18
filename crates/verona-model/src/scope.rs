//! Scopes, attempts, attempt closures, and the attempt environment (spec 6).
//! Owned by #87.
//!
//! A [`Scope`] is one immutable goal. A [`ScopeAttempt`] is one execution of
//! it, under a particular parent attempt, at a particular insertion point.
//! An [`AttemptClosure`] records how an attempt ended. The relations between
//! attempts and between scopes (spec 6.2) are the `retry_of`, `continues`
//! and `revises` fields; [`Relation`] names them. [`AttemptEnvironment`] and
//! [`EffectiveEnvironment`] describe what an open attempt owns (spec 6.3).
//!
//! # Goals do not change
//!
//! Every field of a [`Scope`] is private and has a read accessor, so a goal
//! cannot be changed after the scope is built:
//!
//! ```compile_fail,E0616
//! use verona_model::id::ObjectRef;
//! # fn scope() -> verona_model::scope::Scope { unimplemented!() }
//!
//! let mut scope = scope();
//! scope.goal_ref = ObjectRef::of(b"a different goal"); // error: private field
//! ```
//!
//! The same code with the assignment replaced by a read through the
//! accessor compiles, so the example above fails only at the assignment:
//!
//! ```no_run
//! use verona_model::id::ObjectRef;
//! # fn scope() -> verona_model::scope::Scope { unimplemented!() }
//!
//! let mut scope = scope();
//! let goal: ObjectRef = scope.goal_ref();
//! ```
//!
//! Changing a goal means building a successor scope with
//! [`Scope::successor`], whose `revises` names the old one (spec 6.2, 8.4).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::id::{
    AttemptId, GrantId, ObjectRef, OperationId, OutcomeId, RevisionId, ScopeId, SessionId,
};
use crate::operation::OperationDisposition;
use crate::proposal::{SignalHint, SignalKind};
use crate::refs::{ActorRef, EntryRef, EventRef};

/// How a scope came to be declared (spec 6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Declaration {
    /// Declared before the work, by an opening marker (`scope.enter`).
    Upfront,
    /// Declared after the work, by a fold over a range that already
    /// happened (spec 8.6).
    Retroactive,
}

/// Everything needed to build a [`Scope`] (spec 6.1).
///
/// The fields are public so a caller can fill them in; [`Scope::new`]
/// consumes the draft, and the resulting scope has no way to change them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeDraft {
    /// The scope's globally unique id.
    pub id: ScopeId,
    /// The full statement of the goal, with its success criteria.
    pub goal_ref: ObjectRef,
    /// The short form of the goal shown by default.
    pub goal_brief_ref: Option<ObjectRef>,
    /// The outcome contract. Opaque to the data model.
    pub outcome_contract_ref: Option<ObjectRef>,
    /// Signal kinds this scope is well placed to receive (spec 8.3).
    pub signal_hints: Vec<SignalHint>,
    /// Who set the goal: user, model, harness, or command.
    pub goal_authority: ActorRef,
    /// Whether the scope was declared up front or retroactively.
    pub declared: Declaration,
    /// The scope this one replaces, if any (spec 6.2).
    pub revises: Option<ScopeId>,
    /// The command or other template the scope came from, if any (spec 11.4).
    pub template_ref: Option<ObjectRef>,
    /// The event that defined the scope.
    pub defined_by: EventRef,
}

/// One immutable goal, optionally with an outcome contract (spec 6.1).
///
/// A scope identifies a purpose. Its goal, brief, and contract are immutable
/// objects, and this type exposes them only through read accessors. When the
/// goal should change, the harness replaces the scope with a successor built
/// by [`Scope::successor`], whose [`revises`](Scope::revises) names this one
/// (spec 6.2, 8.4).
///
/// The goal and its success criteria are visible to the model working on
/// the scope. The working context shows the brief form by default, and the
/// full statement can be loaded when needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    id: ScopeId,
    goal_ref: ObjectRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    goal_brief_ref: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome_contract_ref: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    signal_hints: Vec<SignalHint>,
    goal_authority: ActorRef,
    declared: Declaration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revises: Option<ScopeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    template_ref: Option<ObjectRef>,
    defined_by: EventRef,
}

impl Scope {
    /// Builds a scope from a draft.
    #[must_use]
    pub fn new(draft: ScopeDraft) -> Self {
        let ScopeDraft {
            id,
            goal_ref,
            goal_brief_ref,
            outcome_contract_ref,
            signal_hints,
            goal_authority,
            declared,
            revises,
            template_ref,
            defined_by,
        } = draft;
        Self {
            id,
            goal_ref,
            goal_brief_ref,
            outcome_contract_ref,
            signal_hints,
            goal_authority,
            declared,
            revises,
            template_ref,
            defined_by,
        }
    }

    /// Builds the scope that replaces this one with a revised goal
    /// (spec 6.2, 8.4).
    ///
    /// The successor's `revises` is set to this scope's id, whatever the
    /// draft says. This scope is left as it was.
    #[must_use]
    pub fn successor(&self, draft: ScopeDraft) -> Self {
        Self::new(ScopeDraft {
            revises: Some(self.id),
            ..draft
        })
    }

    /// The scope's globally unique id.
    #[must_use]
    pub const fn id(&self) -> ScopeId {
        self.id
    }

    /// The full statement of the goal, with its success criteria.
    #[must_use]
    pub const fn goal_ref(&self) -> ObjectRef {
        self.goal_ref
    }

    /// The short form of the goal shown by default, if one was given.
    #[must_use]
    pub const fn goal_brief_ref(&self) -> Option<ObjectRef> {
        self.goal_brief_ref
    }

    /// The form of the goal the working context shows by default: the
    /// brief if there is one, otherwise the full statement (spec 6.1).
    #[must_use]
    pub fn shown_goal_ref(&self) -> ObjectRef {
        self.goal_brief_ref.unwrap_or(self.goal_ref)
    }

    /// The outcome contract, if any. Opaque to the data model.
    #[must_use]
    pub const fn outcome_contract_ref(&self) -> Option<ObjectRef> {
        self.outcome_contract_ref
    }

    /// Signal kinds this scope is well placed to receive (spec 8.3).
    #[must_use]
    pub fn signal_hints(&self) -> &[SignalHint] {
        &self.signal_hints
    }

    /// Whether one of this scope's hints names `kind` (spec 8.3).
    ///
    /// A match is strong evidence for a resolver. No match excludes
    /// nothing: any attempt can receive any signal.
    #[must_use]
    pub fn hints_at(&self, kind: &SignalKind) -> bool {
        self.signal_hints.iter().any(|hint| hint.matches(kind))
    }

    /// Who set the goal.
    #[must_use]
    pub const fn goal_authority(&self) -> &ActorRef {
        &self.goal_authority
    }

    /// Whether the scope was declared up front or retroactively.
    #[must_use]
    pub const fn declared(&self) -> Declaration {
        self.declared
    }

    /// The scope this one replaces, if any (spec 6.2).
    #[must_use]
    pub const fn revises(&self) -> Option<ScopeId> {
        self.revises
    }

    /// The command or other template the scope came from, if any.
    #[must_use]
    pub const fn template_ref(&self) -> Option<ObjectRef> {
        self.template_ref
    }

    /// The event that defined the scope.
    #[must_use]
    pub const fn defined_by(&self) -> &EventRef {
        &self.defined_by
    }
}

/// Where an attempt's body runs (spec 6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    /// The attempt shares its parent's context and collapses in place.
    Inline,
    /// The attempt runs in a child session that does not see the parent's
    /// context, and is not on the parent's stack (spec 14.2).
    Detached,
}

/// The range of existing entries a retroactive attempt covers (spec 6.1,
/// 8.6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CoveredRange {
    /// The entry just before the covered range.
    pub after: EntryRef,
    /// The last entry in the covered range.
    pub through: EntryRef,
}

/// One execution of a scope under a particular parent attempt (spec 6.1).
///
/// A retry gets a new attempt id. It does not overwrite or reopen the old
/// attempt. Use `parent_attempt_id` for execution containment: logical
/// scope ids alone do not form one permanent tree, because the same purpose
/// may be retried under a fresh parent attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeAttempt {
    /// The attempt's id.
    pub id: AttemptId,
    /// The scope this attempt executes.
    pub scope_id: ScopeId,
    /// The attempt this one runs inside, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt_id: Option<AttemptId>,
    /// The earlier attempt of the same scope that this one retries
    /// (spec 6.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<AttemptId>,
    /// The earlier attempt of the same scope whose work this one carries
    /// forward by a handoff (spec 6.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<AttemptId>,
    /// Where the attempt's body runs (spec 6.3).
    pub execution: Execution,
    /// The opening or succession marker, for an inline attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<EntryRef>,
    /// The range the attempt covers, for a retroactive attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covers: Option<CoveredRange>,
    /// The child session that runs the body, for a detached attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<SessionId>,
    /// The context after the marker and initial content were added.
    pub started_revision_id: RevisionId,
    /// The event that defined the attempt.
    pub defined_by: EventRef,
}

impl ScopeAttempt {
    /// The attempt-to-attempt relations this attempt records (spec 6.2),
    /// each with the earlier attempt it points at.
    #[must_use]
    pub fn relations(&self) -> Vec<(Relation, AttemptId)> {
        let retry = self.retry_of.map(|id| (Relation::RetryOf, id));
        let continues = self.continues.map(|id| (Relation::Continues, id));
        retry.into_iter().chain(continues).collect()
    }
}

/// A relation between attempts or between scopes (spec 6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    /// Between attempts of the same scope: a new try from the resume point.
    /// The earlier attempt failed or was abandoned.
    RetryOf,
    /// Between attempts of the same scope: the same goal, with work carried
    /// forward by a handoff (spec 8.4, 10.3, 10.4).
    Continues,
    /// Between scopes: the goal changed. The successor replaces its
    /// predecessor, whose attempt closes as
    /// [`superseded`](ClosureDisposition::Superseded).
    Revises,
}

/// How an attempt's execution ended (spec 6.1).
///
/// The disposition describes execution and control flow. Domain result
/// semantics stay separate: a discovery attempt can complete normally with
/// "no sufficient tool found."
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosureDisposition {
    /// The attempt finished and its goal was met.
    Completed,
    /// The attempt failed.
    Failed,
    /// The attempt was given up.
    Abandoned,
    /// The attempt was closed by an unwind from below (spec 8.3).
    Unwound,
    /// The attempt's scope was replaced by a successor that revises it
    /// (spec 8.4).
    Superseded,
    /// The attempt was replaced by a fresh attempt of the same scope that
    /// continues it (spec 8.4).
    Continued,
}

/// The record of an attempt's closure (spec 6.1).
///
/// A closure records a disposition for each outstanding operation anchored
/// to the attempt (spec 12.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptClosure {
    /// The attempt that closed.
    pub attempt_id: AttemptId,
    /// How its execution ended.
    pub disposition: ClosureDisposition,
    /// Why, if a reason was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_ref: Option<ObjectRef>,
    /// The outcome recorded for the attempt, if any (spec 9.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_id: Option<OutcomeId>,
    /// What happened to each operation anchored to the attempt (spec 12.2).
    pub operations: Vec<OperationDisposition>,
    /// The event that closed the attempt.
    pub defined_by: EventRef,
}

/// What one open attempt owns besides a region of context (spec 6.3).
///
/// The goal and contract come through the scope. Capability loads leave
/// with the attempt's region. Grants scoped to the attempt end when it
/// closes, and a rewind inside the attempt neither restores nor removes
/// them, because they are control state rather than context. Operations
/// anchored to the attempt each get a disposition at closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptEnvironment {
    /// The attempt.
    pub attempt_id: AttemptId,
    /// Its scope, which carries the goal and contract.
    pub scope_id: ScopeId,
    /// Where the attempt's body runs.
    pub execution: Execution,
    /// Capabilities loaded inside the attempt's region (spec 11).
    #[serde(default)]
    pub capabilities: Vec<ObjectRef>,
    /// Permission grants scoped to the attempt (spec 12.1).
    #[serde(default)]
    pub grants: Vec<GrantId>,
    /// Operations anchored to the attempt (spec 12.2).
    #[serde(default)]
    pub operations: Vec<OperationId>,
}

/// The effective environment at one point: the union of the attempt
/// environments down the live stack (spec 6.3).
///
/// `goals` lists the stack's scopes from the root upward. That list is also
/// what a reviewing policy sees: each goal justified by the one beneath it
/// (spec 7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveEnvironment {
    /// The live stack's scopes, from the root upward.
    pub goals: Vec<ScopeId>,
    /// Every capability loaded by an attempt on the stack.
    pub capabilities: BTreeSet<ObjectRef>,
    /// Every grant scoped to an attempt on the stack.
    pub grants: BTreeSet<GrantId>,
    /// Every operation anchored to an attempt on the stack.
    pub operations: BTreeSet<OperationId>,
}

impl EffectiveEnvironment {
    /// Unions the environments of a live stack, given from the root upward.
    #[must_use]
    pub fn from_stack<'a>(stack: impl IntoIterator<Item = &'a AttemptEnvironment>) -> Self {
        let mut effective = Self::default();
        for env in stack {
            effective.goals.push(env.scope_id);
            effective
                .capabilities
                .extend(env.capabilities.iter().copied());
            effective.grants.extend(env.grants.iter().copied());
            effective.operations.extend(env.operations.iter().copied());
        }
        effective
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::id::{EventId, IdGen, SequentialIdGen};
    use crate::operation::{OperationDispositionKind, OperationOwner};

    fn event_ref(ids: &SequentialIdGen, session_id: SessionId) -> EventRef {
        let event_id: EventId = ids.next_id();
        EventRef {
            session_id,
            event_id,
        }
    }

    fn entry_ref(ids: &SequentialIdGen, session_id: SessionId) -> EntryRef {
        EntryRef {
            session_id,
            entry_id: ids.next_id(),
        }
    }

    fn draft(ids: &SequentialIdGen, session_id: SessionId) -> ScopeDraft {
        ScopeDraft {
            id: ids.next_id(),
            goal_ref: ObjectRef::of(b"fix the build"),
            goal_brief_ref: Some(ObjectRef::of(b"build")),
            outcome_contract_ref: None,
            signal_hints: vec![SignalHint {
                kinds: vec![SignalKind::GOAL_INFEASIBLE],
                note_ref: None,
            }],
            goal_authority: ActorRef::User,
            declared: Declaration::Upfront,
            revises: None,
            template_ref: None,
            defined_by: event_ref(ids, session_id),
        }
    }

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(value).expect("serialize");
        let back: T = serde_json::from_value(json.clone()).expect("deserialize");
        assert_eq!(&back, value);
        json
    }

    #[test]
    fn scope_round_trips_and_omits_absent_fields() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let scope = Scope::new(draft(&ids, session_id));
        let json = round_trip(&scope);
        let object = json.as_object().expect("object");
        assert!(object.contains_key("goal_brief_ref"));
        assert!(!object.contains_key("outcome_contract_ref"));
        assert!(!object.contains_key("revises"));
        assert_eq!(object["declared"], json!("upfront"));
        assert_eq!(
            object["signal_hints"][0]["kinds"],
            json!(["goal_infeasible"])
        );
    }

    #[test]
    fn scope_reads_back_what_the_draft_set() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let d = draft(&ids, session_id);
        let scope = Scope::new(d.clone());
        assert_eq!(scope.id(), d.id);
        assert_eq!(scope.goal_ref(), d.goal_ref);
        assert_eq!(scope.goal_brief_ref(), d.goal_brief_ref);
        assert_eq!(scope.shown_goal_ref(), ObjectRef::of(b"build"));
        assert_eq!(scope.outcome_contract_ref(), None);
        assert_eq!(scope.goal_authority(), &ActorRef::User);
        assert_eq!(scope.declared(), Declaration::Upfront);
        assert_eq!(scope.revises(), None);
        assert_eq!(scope.template_ref(), None);
        assert_eq!(scope.defined_by(), &d.defined_by);
        assert!(scope.hints_at(&SignalKind::GOAL_INFEASIBLE));
        assert!(!scope.hints_at(&SignalKind::GOAL_MOOT));
    }

    #[test]
    fn shown_goal_falls_back_to_the_full_statement() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let scope = Scope::new(ScopeDraft {
            goal_brief_ref: None,
            ..draft(&ids, session_id)
        });
        assert_eq!(scope.shown_goal_ref(), scope.goal_ref());
    }

    #[test]
    fn successor_revises_the_old_scope_and_leaves_it_unchanged() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let old = Scope::new(draft(&ids, session_id));
        let before = old.clone();
        let new = old.successor(ScopeDraft {
            goal_ref: ObjectRef::of(b"fix the build on the new toolchain"),
            revises: None,
            ..draft(&ids, session_id)
        });
        assert_eq!(new.revises(), Some(old.id()));
        assert_ne!(new.id(), old.id());
        assert_eq!(old, before);
    }

    #[test]
    fn attempt_round_trips_with_relations() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let earlier: AttemptId = ids.next_id();
        let attempt = ScopeAttempt {
            id: ids.next_id(),
            scope_id: ids.next_id(),
            parent_attempt_id: Some(ids.next_id()),
            retry_of: Some(earlier),
            continues: None,
            execution: Execution::Inline,
            opened_by: Some(entry_ref(&ids, session_id)),
            covers: None,
            child_session_id: None,
            started_revision_id: ids.next_id(),
            defined_by: event_ref(&ids, session_id),
        };
        let json = round_trip(&attempt);
        assert_eq!(json["execution"], json!("inline"));
        assert!(json.get("continues").is_none());
        assert_eq!(attempt.relations(), vec![(Relation::RetryOf, earlier)]);
    }

    #[test]
    fn retroactive_and_detached_attempts_round_trip() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let retroactive = ScopeAttempt {
            id: ids.next_id(),
            scope_id: ids.next_id(),
            parent_attempt_id: None,
            retry_of: None,
            continues: Some(ids.next_id()),
            execution: Execution::Inline,
            opened_by: None,
            covers: Some(CoveredRange {
                after: entry_ref(&ids, session_id),
                through: entry_ref(&ids, session_id),
            }),
            child_session_id: None,
            started_revision_id: ids.next_id(),
            defined_by: event_ref(&ids, session_id),
        };
        round_trip(&retroactive);
        let detached = ScopeAttempt {
            execution: Execution::Detached,
            covers: None,
            child_session_id: Some(ids.next_id()),
            ..retroactive
        };
        let json = round_trip(&detached);
        assert_eq!(json["execution"], json!("detached"));
    }

    #[test]
    fn closure_round_trips_every_disposition() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        for (disposition, text) in [
            (ClosureDisposition::Completed, "completed"),
            (ClosureDisposition::Failed, "failed"),
            (ClosureDisposition::Abandoned, "abandoned"),
            (ClosureDisposition::Unwound, "unwound"),
            (ClosureDisposition::Superseded, "superseded"),
            (ClosureDisposition::Continued, "continued"),
        ] {
            let closure = AttemptClosure {
                attempt_id: ids.next_id(),
                disposition,
                reason_ref: Some(ObjectRef::of(b"why")),
                outcome_id: Some(ids.next_id()),
                operations: vec![OperationDisposition {
                    operation_id: ids.next_id(),
                    disposition: OperationDispositionKind::Transferred,
                    new_owner: Some(OperationOwner::Attempt(ids.next_id())),
                }],
                defined_by: event_ref(&ids, session_id),
            };
            let json = round_trip(&closure);
            assert_eq!(json["disposition"], json!(text));
            assert_eq!(json["operations"][0]["disposition"], json!("transferred"));
        }
    }

    #[test]
    fn relation_names_match_the_spec() {
        for (relation, text) in [
            (Relation::RetryOf, "retry_of"),
            (Relation::Continues, "continues"),
            (Relation::Revises, "revises"),
        ] {
            assert_eq!(round_trip(&relation), json!(text));
        }
    }

    #[test]
    fn effective_environment_is_the_union_down_the_stack() {
        let ids = SequentialIdGen::new();
        let shared_grant: GrantId = ids.next_id();
        let root = AttemptEnvironment {
            attempt_id: ids.next_id(),
            scope_id: ids.next_id(),
            execution: Execution::Inline,
            capabilities: vec![ObjectRef::of(b"manual")],
            grants: vec![shared_grant],
            operations: vec![ids.next_id()],
        };
        let top = AttemptEnvironment {
            attempt_id: ids.next_id(),
            scope_id: ids.next_id(),
            execution: Execution::Inline,
            capabilities: vec![ObjectRef::of(b"skill")],
            grants: vec![shared_grant, ids.next_id()],
            operations: vec![],
        };
        round_trip(&root);
        let effective = EffectiveEnvironment::from_stack([&root, &top]);
        assert_eq!(effective.goals, vec![root.scope_id, top.scope_id]);
        assert_eq!(effective.capabilities.len(), 2);
        assert_eq!(effective.grants.len(), 2);
        assert_eq!(effective.operations.len(), 1);
    }
}
