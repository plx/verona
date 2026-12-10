//! Configuration, session controls, and grants. Owned by #88.
//!
//! Spec 3.1 says every piece of harness state comes from the journal. The
//! starting configuration is not read from a settings file at startup: it
//! arrives as [`ConfigApplied`] events that carry resolved values and say
//! where they came from. Model choice, effort, permission changes, and the
//! other user actions are events too.
//!
//! Spec 12.1 keeps live controls and grants outside the rollbackable
//! context. A rewind, fold, or new epoch never restores an old permission
//! mode, never replenishes spent budget, and never brings back a grant that
//! has ended (invariant 16 in spec 18.1).
//!
//! [`CancellationRequested`], the payload of `control.cancellation_requested`
//! with its optional [`CancellationTarget`], comes from #368.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::id::{AttemptId, GrantId, InvocationId, ObjectRef};
use crate::refs::{ActorRef, EventRef, SourceRef};

/// The layer a piece of configuration was applied from. Spec 3.1.
///
/// Later layers do not erase earlier events: each application is its own
/// event, and the effective configuration is what the journal says after
/// applying them in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigLayer {
    /// The harness's built-in defaults.
    Default,
    /// The user's global settings.
    Global,
    /// Settings for the project the session belongs to.
    Project,
    /// Options given when the harness was started for this session.
    Invocation,
    /// A command the user issued during the session, such as choosing a
    /// model or changing effort.
    UserAction,
    /// Configuration carried over from a predecessor session (10.4).
    Predecessor,
}

/// A configuration snapshot applied to the session. Spec 3.1.
///
/// `session.created` carries identity and nothing else. The configuration
/// arrives afterwards as one or more of these, each holding the resolved
/// values rather than a path to read again. A session never observes a later
/// change to a settings file unless another `ConfigApplied` applies it.
///
/// ```
/// use verona_model::control::{ConfigApplied, ConfigLayer};
/// use verona_model::id::ObjectRef;
///
/// let applied = ConfigApplied {
///     layer: ConfigLayer::UserAction,
///     values_ref: ObjectRef::of(br#"{"model":"claude-opus-5-5"}"#),
///     source: None,
/// };
/// let json = serde_json::to_value(&applied).unwrap();
/// assert_eq!(json["layer"], "user_action");
/// assert!(json.get("source").is_none());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigApplied {
    /// Which layer the values came from.
    pub layer: ConfigLayer,
    /// The resolved values, as an immutable object.
    pub values_ref: ObjectRef,
    /// Where the values came from: a file digest, a command, or a
    /// predecessor session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceRef>,
}

/// Who decides a kind of decision. Spec 7, "Approval modes".
///
/// The same three modes govern tool permissions, lifecycle proposals,
/// dispositions of anchored entries, and signal resolution.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// The user decides, with standing approvals for patterns already
    /// allowed. The default, because it is the conservative choice.
    #[default]
    Manual,
    /// A host rule accepts every proposal.
    AcceptAll,
    /// A reviewing model accepts what it can judge and escalates the rest
    /// to the user.
    Auto,
}

/// A kind of decision whose approval mode can be set on its own. Spec 7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    /// Whether a tool action may run.
    ToolPermission,
    /// Lifecycle proposals: enter, finish, raise, succeed, retry, rewind,
    /// and fold.
    LifecycleProposal,
    /// Dispositions of anchored entries, such as a user message (4.6).
    Disposition,
    /// Where a raised signal is resolved (8.3).
    SignalResolution,
}

/// The approval mode for each kind of decision. Spec 7.
///
/// The default is [`ApprovalMode::Manual`] for every kind.
///
/// ```
/// use verona_model::control::{ApprovalMode, ApprovalModes, DecisionKind};
///
/// let mut modes = ApprovalModes::default();
/// modes.set(DecisionKind::LifecycleProposal, ApprovalMode::AcceptAll);
/// assert_eq!(modes.get(DecisionKind::LifecycleProposal), ApprovalMode::AcceptAll);
/// assert_eq!(modes.get(DecisionKind::Disposition), ApprovalMode::Manual);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ApprovalModes {
    /// Mode for tool permissions.
    pub tool_permission: ApprovalMode,
    /// Mode for lifecycle proposals.
    pub lifecycle_proposal: ApprovalMode,
    /// Mode for dispositions of anchored entries.
    pub disposition: ApprovalMode,
    /// Mode for signal resolution.
    pub signal_resolution: ApprovalMode,
}

impl ApprovalModes {
    /// The mode for one kind of decision.
    #[must_use]
    pub const fn get(&self, kind: DecisionKind) -> ApprovalMode {
        match kind {
            DecisionKind::ToolPermission => self.tool_permission,
            DecisionKind::LifecycleProposal => self.lifecycle_proposal,
            DecisionKind::Disposition => self.disposition,
            DecisionKind::SignalResolution => self.signal_resolution,
        }
    }

    /// Sets the mode for one kind of decision.
    pub fn set(&mut self, kind: DecisionKind, mode: ApprovalMode) {
        let slot = match kind {
            DecisionKind::ToolPermission => &mut self.tool_permission,
            DecisionKind::LifecycleProposal => &mut self.lifecycle_proposal,
            DecisionKind::Disposition => &mut self.disposition,
            DecisionKind::SignalResolution => &mut self.signal_resolution,
        };
        *slot = mode;
    }
}

/// A cumulative budget and what has been spent against it. Spec 12.1.
///
/// Spending only grows. A context change cannot replenish it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Budget {
    /// The limit, or `None` when the budget only counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// The amount spent so far.
    pub spent: u64,
}

impl Budget {
    /// True when a limit is set and spending has reached it.
    #[must_use]
    pub const fn is_exhausted(&self) -> bool {
        match self.limit {
            Some(limit) => self.spent >= limit,
            None => false,
        }
    }

    /// What is left before the limit, or `None` when there is no limit.
    #[must_use]
    pub const fn remaining(&self) -> Option<u64> {
        match self.limit {
            Some(limit) => Some(limit.saturating_sub(self.spent)),
            None => None,
        }
    }
}

/// One change to the session's live controls. Spec 3.3 and 12.1.
///
/// Each change is the payload of a control event. Grants have their own
/// records, [`Grant`] and [`GrantEnded`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlChange {
    /// Sets who decides one kind of decision.
    ApprovalMode {
        /// The kind of decision.
        decision: DecisionKind,
        /// The new mode.
        mode: ApprovalMode,
    },
    /// Asks the session to stop its current work. Requesting cancellation is
    /// not proof that anything stopped (12.2).
    CancellationRequested,
    /// Withdraws a cancellation request that is still in force.
    CancellationCleared,
    /// Sets or removes the limit of a named budget.
    BudgetLimit {
        /// The budget's name, an open set such as `tokens`.
        budget: String,
        /// The new limit, or `None` to remove it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
    /// Records spending against a named budget.
    BudgetSpent {
        /// The budget's name.
        budget: String,
        /// The amount spent.
        amount: u64,
    },
}

/// The payload of `control.cancellation_requested`. Spec 12.1.
///
/// The envelope's actor says who asked. Without a target, the request
/// covers the session's current work. The event records a request and
/// nothing more: what actually stopped is recorded by the invocation and
/// operation events that follow (spec 12.2, 13.3).
///
/// Both fields are optional, so the empty payload an older journal holds
/// still reads:
///
/// ```
/// use verona_model::control::CancellationRequested;
///
/// let request: CancellationRequested = serde_json::from_str("{}").unwrap();
/// assert_eq!(request, CancellationRequested::default());
/// assert_eq!(serde_json::to_string(&request).unwrap(), "{}");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CancellationRequested {
    /// What to cancel, or `None` for the session's current work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<CancellationTarget>,
    /// Why, as an immutable object, if a reason was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_ref: Option<ObjectRef>,
}

/// What a cancellation request names. Spec 12.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CancellationTarget {
    /// One attempt and the work below it.
    Attempt {
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// One model invocation.
    Invocation {
        /// The invocation.
        invocation_id: InvocationId,
    },
}

/// The session's live controls, as the journal leaves them. Spec 12.1.
///
/// This is the `controls` part of the session state. It is changed only by
/// control events, so an old context checkpoint cannot restore an old
/// approval mode or replenish spent budget:
///
/// ```
/// use verona_model::control::{ControlChange, CurrentControlState};
/// # use verona_model::id::{EventId, IdGen, SequentialIdGen, SessionId};
/// # use verona_model::refs::EventRef;
/// # let ids = SequentialIdGen::new();
/// # let session_id: SessionId = ids.next_id();
/// # let mut at = || EventRef { session_id, event_id: ids.next_id::<EventId>() };
///
/// let mut controls = CurrentControlState::default();
/// controls.apply(&ControlChange::BudgetLimit { budget: "tokens".into(), limit: Some(100) }, at());
/// controls.apply(&ControlChange::BudgetSpent { budget: "tokens".into(), amount: 60 }, at());
/// controls.apply(&ControlChange::BudgetSpent { budget: "tokens".into(), amount: 50 }, at());
/// assert!(controls.budgets["tokens"].is_exhausted());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CurrentControlState {
    /// Who decides each kind of decision.
    #[serde(default)]
    pub approval: ApprovalModes,
    /// The event that requested cancellation, while the request is in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation: Option<EventRef>,
    /// What the request in force names, when it names a target. `None`
    /// with a request in force means the session's current work (spec 12.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_target: Option<CancellationTarget>,
    /// Cumulative budgets, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub budgets: BTreeMap<String, Budget>,
    /// The control revision: the last event that changed any control, or
    /// `None` before the first change. An invocation input records it as
    /// `control_revision_ref` (13.1), and an accepted transition records
    /// the one it validated (14.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<EventRef>,
}

impl CurrentControlState {
    /// Applies one control change committed by the event `at`, and makes
    /// `at` the control revision.
    ///
    /// Spending saturates at `u64::MAX` rather than wrapping.
    pub fn apply(&mut self, change: &ControlChange, at: EventRef) {
        match change {
            ControlChange::ApprovalMode { decision, mode } => self.approval.set(*decision, *mode),
            ControlChange::CancellationRequested => {
                self.cancellation = Some(at);
                self.cancellation_target = None;
            }
            ControlChange::CancellationCleared => {
                self.cancellation = None;
                self.cancellation_target = None;
            }
            ControlChange::BudgetLimit { budget, limit } => {
                self.budgets.entry(budget.clone()).or_default().limit = *limit;
            }
            ControlChange::BudgetSpent { budget, amount } => {
                let entry = self.budgets.entry(budget.clone()).or_default();
                entry.spent = entry.spent.saturating_add(*amount);
            }
        }
        self.revision = Some(at);
    }

    /// Applies a `control.cancellation_requested` event `at`: the request
    /// is in force, for its target or for the session's current work, and
    /// `at` becomes the control revision. A newer request replaces an older
    /// one.
    pub const fn request_cancellation(&mut self, request: &CancellationRequested, at: EventRef) {
        self.cancellation = Some(at);
        self.cancellation_target = request.target;
        self.revision = Some(at);
    }
}

/// What a grant covers. Spec 12.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GrantScope {
    /// The grant lasts for the session.
    Session,
    /// The grant lasts while one attempt is open.
    Attempt {
        /// The attempt whose closure ends the grant.
        attempt_id: AttemptId,
    },
}

/// A permission granted during the session. Spec 12.1.
///
/// A grant is control state, not context. One scoped to an attempt ends
/// when that attempt closes, including by unwind (8.3). A rewind inside the
/// attempt neither restores nor removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The grant's identity.
    pub id: GrantId,
    /// What the grant permits, as an immutable object.
    pub permits_ref: ObjectRef,
    /// Whether the grant lasts for the session or for one attempt.
    pub scope: GrantScope,
    /// Who granted it.
    pub granted_by: ActorRef,
    /// The event that recorded the grant.
    pub defined_by: EventRef,
}

impl Grant {
    /// True when closing `attempt` ends this grant: the grant is scoped to
    /// exactly that attempt.
    ///
    /// The caller applies this to every attempt a transition closes, so an
    /// unwind through several levels ends the grants of each.
    #[must_use]
    pub fn ends_with(&self, attempt: AttemptId) -> bool {
        self.scope
            == GrantScope::Attempt {
                attempt_id: attempt,
            }
    }
}

/// Why a grant ended. Spec 12.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GrantEndReason {
    /// The attempt the grant was scoped to closed, by any route.
    AttemptClosed {
        /// The attempt that closed.
        attempt_id: AttemptId,
    },
    /// Someone withdrew the grant.
    Revoked {
        /// Who withdrew it.
        by: ActorRef,
    },
}

/// The record that a grant has ended. Spec 12.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEnded {
    /// The grant that ended.
    pub grant_id: GrantId,
    /// Why it ended.
    pub reason: GrantEndReason,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::{EventId, IdGen, SequentialIdGen, SessionId};

    fn round_trip<T>(value: &T) -> serde_json::Value
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_value(value).unwrap();
        let back: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&back, value);
        json
    }

    struct Fixture {
        ids: SequentialIdGen,
        session_id: SessionId,
    }

    impl Fixture {
        fn new() -> Self {
            let ids = SequentialIdGen::new();
            let session_id = ids.next_id();
            Self { ids, session_id }
        }

        fn event(&self) -> EventRef {
            EventRef {
                session_id: self.session_id,
                event_id: self.ids.next_id::<EventId>(),
            }
        }
    }

    #[test]
    fn cancellation_request_round_trips_with_each_target() {
        let f = Fixture::new();
        let attempt_id: AttemptId = f.ids.next_id();
        let invocation_id: InvocationId = f.ids.next_id();

        let empty: CancellationRequested = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, CancellationRequested::default());
        assert_eq!(round_trip(&empty), serde_json::json!({}));

        let at_attempt = CancellationRequested {
            target: Some(CancellationTarget::Attempt { attempt_id }),
            reason_ref: Some(ObjectRef::of(b"user pressed stop")),
        };
        assert_eq!(
            round_trip(&at_attempt),
            serde_json::json!({
                "target": { "type": "attempt", "attempt_id": attempt_id.to_string() },
                "reason_ref": ObjectRef::of(b"user pressed stop").to_string(),
            })
        );
        let at_invocation = CancellationRequested {
            target: Some(CancellationTarget::Invocation { invocation_id }),
            reason_ref: None,
        };
        assert_eq!(
            round_trip(&at_invocation)["target"],
            serde_json::json!({ "type": "invocation", "invocation_id": invocation_id.to_string() })
        );
    }

    #[test]
    fn a_cancellation_request_records_its_target_until_cleared() {
        let f = Fixture::new();
        let attempt_id: AttemptId = f.ids.next_id();
        let mut controls = CurrentControlState::default();

        let targeted = f.event();
        controls.request_cancellation(
            &CancellationRequested {
                target: Some(CancellationTarget::Attempt { attempt_id }),
                reason_ref: None,
            },
            targeted,
        );
        assert_eq!(controls.cancellation, Some(targeted));
        assert_eq!(
            controls.cancellation_target,
            Some(CancellationTarget::Attempt { attempt_id })
        );
        assert_eq!(controls.revision, Some(targeted));

        let whole = f.event();
        controls.request_cancellation(&CancellationRequested::default(), whole);
        assert_eq!(controls.cancellation, Some(whole));
        assert_eq!(controls.cancellation_target, None);

        controls.request_cancellation(
            &CancellationRequested {
                target: Some(CancellationTarget::Attempt { attempt_id }),
                reason_ref: None,
            },
            f.event(),
        );
        controls.apply(&ControlChange::CancellationCleared, f.event());
        assert_eq!(controls.cancellation, None);
        assert_eq!(controls.cancellation_target, None);
    }

    #[test]
    fn config_applied_round_trips_with_every_layer() {
        let f = Fixture::new();
        for layer in [
            ConfigLayer::Default,
            ConfigLayer::Global,
            ConfigLayer::Project,
            ConfigLayer::Invocation,
            ConfigLayer::UserAction,
            ConfigLayer::Predecessor,
        ] {
            let applied = ConfigApplied {
                layer,
                values_ref: ObjectRef::of(b"{}"),
                source: Some(SourceRef::Event { event: f.event() }),
            };
            round_trip(&applied);
        }
        let json = round_trip(&ConfigApplied {
            layer: ConfigLayer::Predecessor,
            values_ref: ObjectRef::of(b"{}"),
            source: None,
        });
        assert_eq!(json["layer"], "predecessor");
        assert!(json.get("source").is_none());
    }

    #[test]
    fn approval_modes_default_to_manual_and_round_trip() {
        let modes = ApprovalModes::default();
        for kind in [
            DecisionKind::ToolPermission,
            DecisionKind::LifecycleProposal,
            DecisionKind::Disposition,
            DecisionKind::SignalResolution,
        ] {
            assert_eq!(modes.get(kind), ApprovalMode::Manual);
        }
        let mut modes = modes;
        modes.set(DecisionKind::SignalResolution, ApprovalMode::Auto);
        modes.set(DecisionKind::ToolPermission, ApprovalMode::AcceptAll);
        let json = round_trip(&modes);
        assert_eq!(json["signal_resolution"], "auto");
        assert_eq!(json["tool_permission"], "accept_all");
    }

    #[test]
    fn control_changes_round_trip() {
        for change in [
            ControlChange::ApprovalMode {
                decision: DecisionKind::Disposition,
                mode: ApprovalMode::Auto,
            },
            ControlChange::CancellationRequested,
            ControlChange::CancellationCleared,
            ControlChange::BudgetLimit {
                budget: "tokens".into(),
                limit: None,
            },
            ControlChange::BudgetSpent {
                budget: "tokens".into(),
                amount: 7,
            },
        ] {
            round_trip(&change);
        }
        let json = round_trip(&ControlChange::CancellationRequested);
        assert_eq!(
            json,
            serde_json::json!({ "type": "cancellation_requested" })
        );
    }

    #[test]
    fn controls_track_revision_cancellation_and_spending() {
        let f = Fixture::new();
        let mut controls = CurrentControlState::default();
        assert_eq!(controls.revision, None);

        let cancel = f.event();
        controls.apply(&ControlChange::CancellationRequested, cancel);
        assert_eq!(controls.cancellation, Some(cancel));
        assert_eq!(controls.revision, Some(cancel));

        let clear = f.event();
        controls.apply(&ControlChange::CancellationCleared, clear);
        assert_eq!(controls.cancellation, None);
        assert_eq!(controls.revision, Some(clear));

        controls.apply(
            &ControlChange::BudgetSpent {
                budget: "tokens".into(),
                amount: u64::MAX,
            },
            f.event(),
        );
        controls.apply(
            &ControlChange::BudgetSpent {
                budget: "tokens".into(),
                amount: 1,
            },
            f.event(),
        );
        assert_eq!(controls.budgets["tokens"].spent, u64::MAX);
        assert_eq!(controls.budgets["tokens"].remaining(), None);
        assert!(!controls.budgets["tokens"].is_exhausted());

        controls.apply(
            &ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode: ApprovalMode::AcceptAll,
            },
            f.event(),
        );
        round_trip(&controls);
    }

    #[test]
    fn empty_controls_serialize_compactly() {
        let json = round_trip(&CurrentControlState::default());
        assert_eq!(
            json,
            serde_json::json!({
                "approval": {
                    "tool_permission": "manual",
                    "lifecycle_proposal": "manual",
                    "disposition": "manual",
                    "signal_resolution": "manual",
                }
            })
        );
    }

    #[test]
    fn grant_round_trips_and_ends_only_with_its_attempt() {
        let f = Fixture::new();
        let attempt: AttemptId = f.ids.next_id();
        let other: AttemptId = f.ids.next_id();
        let grant = Grant {
            id: f.ids.next_id(),
            permits_ref: ObjectRef::of(b"Bash(cargo test:*)"),
            scope: GrantScope::Attempt {
                attempt_id: attempt,
            },
            granted_by: ActorRef::User,
            defined_by: f.event(),
        };
        let json = round_trip(&grant);
        assert_eq!(json["scope"]["type"], "attempt");
        assert!(grant.ends_with(attempt));
        assert!(!grant.ends_with(other));

        let session_grant = Grant {
            scope: GrantScope::Session,
            ..grant
        };
        let json = round_trip(&session_grant);
        assert_eq!(json["scope"], serde_json::json!({ "type": "session" }));
        assert!(!session_grant.ends_with(attempt));
    }

    #[test]
    fn grant_ended_round_trips() {
        let f = Fixture::new();
        for reason in [
            GrantEndReason::AttemptClosed {
                attempt_id: f.ids.next_id(),
            },
            GrantEndReason::Revoked { by: ActorRef::User },
        ] {
            round_trip(&GrantEnded {
                grant_id: f.ids.next_id(),
                reason,
            });
        }
    }
}
