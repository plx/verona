//! Proposals and verdicts (spec 7), and signals, their resolution, and
//! unwind steps (spec 8.3). Owned by #87.
//!
//! A change to the scope stack is requested by one party and decided by
//! another, even when the second party is a trivial host rule. A
//! [`Proposal`] records the request and a [`Verdict`] the decision. A raise
//! is a proposal whose [`SignalResolution`] plays the part of the verdict.
//!
//! [`ScopeStatus`] is the message that shows the model the facts of a
//! finishing decision.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Who decides a proposal (spec 7, "Approval modes"). Declared in
/// [`crate::control`], because the same setting governs tool permissions.
pub use crate::control::ApprovalMode;
use crate::entry::EntryBody;
use crate::id::{AttemptId, GrantId, ObjectRef, OperationId, PolicyId, ProposalId, SignalId};
use crate::operation::OperationDisposition;
use crate::refs::{ActorRef, EntryRef, EventRef, SourceRef};

/// The lifecycle change a proposal asks for (spec 7, 8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    /// Open a fresh attempt of a new scope.
    Enter,
    /// Close the top attempt, or every attempt up to a named one, with a
    /// result.
    Finish,
    /// Report something beyond the raiser's own goal (spec 8.3).
    Raise,
    /// Replace the top attempt's scope with a successor whose goal is
    /// revised (spec 8.4).
    Succeed,
    /// Make a new try at the same purpose (spec 8.5).
    Retry,
    /// Abandon a line of work inside the current attempt (spec 8.6).
    Rewind,
    /// Settle finished work into a retroactive scope's result (spec 8.6).
    Fold,
    /// Decide what happens to an anchored entry or an operation
    /// (spec 4.6, 12.2).
    Disposition,
}

/// How a proposal reached the host (spec 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalSurface {
    /// A tool call.
    ToolCall,
    /// Markup the model wrote inline in its output, parsed by the host.
    /// Accepted only from model output, never from content the model read.
    InlineMarkup,
    /// The host itself.
    Host,
}

/// What the proposer was shown when it made a proposal (spec 7, "The
/// finishing decision").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InformedBy {
    /// The pressure measurement shown (spec 10.1), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<EventRef>,
    /// The operations still outstanding under the attempt (spec 12.2).
    pub outstanding_operations: Vec<OperationId>,
}

/// A message in which the harness tells the model the status of the top open
/// attempt, for the finishing decision (spec 7).
///
/// The harness writes it for a request and writes a newer one when the facts
/// change, so it is not work of the attempt. The entry is recognized by its
/// sources, which a model cannot set, and never by its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeStatus {
    /// The attempt that the message is about.
    pub attempt_id: AttemptId,
    /// The message.
    pub content_ref: ObjectRef,
    /// The [`InformedBy`] with the operations that the message states. The
    /// invocation that shows the message names the pressure measurement.
    pub informed_by_ref: ObjectRef,
}

impl ScopeStatus {
    /// What the object holds that marks such a message as its first source.
    /// Recorded sessions name this object, so the bytes never change.
    pub const MARKER: &[u8] = b"Verona scope finishing decision inputs v1";

    /// The body of the entry that shows the message. `outstanding` are the
    /// operations that it states.
    #[must_use]
    pub fn into_body(self, outstanding: impl IntoIterator<Item = OperationId>) -> EntryBody {
        let objects = [ObjectRef::of(Self::MARKER), self.informed_by_ref];
        let objects = objects.map(|object| SourceRef::Object { object });
        let operations = outstanding
            .into_iter()
            .map(|operation_id| SourceRef::Operation { operation_id });
        EntryBody::Content {
            content_ref: self.content_ref,
            source_refs: objects.into_iter().chain(operations).collect(),
            origin_attempt_id: Some(self.attempt_id),
            protocol_group_id: None,
        }
    }

    /// The status message that `body` shows, if it is one.
    #[must_use]
    pub fn of(body: &EntryBody) -> Option<Self> {
        let EntryBody::Content {
            content_ref,
            source_refs,
            origin_attempt_id: Some(attempt_id),
            ..
        } = body
        else {
            return None;
        };
        match source_refs.as_slice() {
            [
                SourceRef::Object { object: marker },
                SourceRef::Object {
                    object: informed_by_ref,
                },
                ..,
            ] if *marker == ObjectRef::of(Self::MARKER) => Some(Self {
                attempt_id: *attempt_id,
                content_ref: *content_ref,
                informed_by_ref: *informed_by_ref,
            }),
            _ => None,
        }
    }
}

/// A requested lifecycle change (spec 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    /// The proposal's id.
    pub id: ProposalId,
    /// The change asked for.
    pub kind: ProposalKind,
    /// Who asked. Usually the model, through an invocation.
    pub proposed_by: ActorRef,
    /// How the proposal arrived.
    pub surface: ProposalSurface,
    /// The attempt the proposal concerns, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<AttemptId>,
    /// The goal, draft outcome, signal, revised goal, or disposition.
    pub body_ref: ObjectRef,
    /// What the proposer was shown, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub informed_by: Option<InformedBy>,
    /// The event that recorded the proposal.
    pub defined_by: EventRef,
}

/// The decision on a proposal (spec 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// The transition commits and references the proposal and verdict.
    Accept,
    /// The transition commits with changes made by the decider.
    AcceptModified,
    /// No lifecycle change. The reason is appended as content so the model
    /// can respond.
    Reject,
    /// The question goes to the authority above, ultimately the user. The
    /// attempt stays open.
    Escalate,
}

/// The decision on a proposal and who made it (spec 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// The proposal decided.
    pub proposal_id: ProposalId,
    /// The approval mode in force.
    pub mode: ApprovalMode,
    /// The user, host rule, or reviewing model that decided.
    pub decided_by: ActorRef,
    /// The policy that produced the verdict.
    pub policy_id: PolicyId,
    /// The decision.
    pub decision: Decision,
    /// Why, if a reason was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_ref: Option<ObjectRef>,
    /// The event that recorded the verdict.
    pub defined_by: EventRef,
}

/// The kind of situation a signal reports (spec 8.3).
///
/// The vocabulary is policy, so this is an open set of strings. A value
/// this version does not know is kept as it is. The associated constants
/// are the starting vocabulary.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignalKind(Cow<'static, str>);

impl SignalKind {
    /// The goal cannot be achieved.
    pub const GOAL_INFEASIBLE: Self = Self(Cow::Borrowed("goal_infeasible"));
    /// The work is no longer needed.
    pub const GOAL_MOOT: Self = Self(Cow::Borrowed("goal_moot"));
    /// An assumption behind an enclosing goal is false.
    pub const PREMISE_INVALID: Self = Self(Cow::Borrowed("premise_invalid"));
    /// A decision is needed from above.
    pub const NEEDS_DECISION: Self = Self(Cow::Borrowed("needs_decision"));
    /// The work also satisfied an enclosing goal.
    pub const COMPLETED_EARLY: Self = Self(Cow::Borrowed("completed_early"));

    /// The starting vocabulary of kinds.
    pub const STARTING_VOCABULARY: [Self; 5] = [
        Self::GOAL_INFEASIBLE,
        Self::GOAL_MOOT,
        Self::PREMISE_INVALID,
        Self::NEEDS_DECISION,
        Self::COMPLETED_EARLY,
    ];

    /// A kind with this name. Any string is accepted.
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self(Cow::Owned(kind.into()))
    }

    /// The kind's name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the kind is in the starting vocabulary.
    #[must_use]
    pub fn is_known(&self) -> bool {
        Self::STARTING_VOCABULARY.contains(self)
    }
}

impl fmt::Debug for SignalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for SignalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for SignalKind {
    fn from(kind: &str) -> Self {
        Self::new(kind)
    }
}

impl From<String> for SignalKind {
    fn from(kind: String) -> Self {
        Self::new(kind)
    }
}

/// A report from an attempt that something beyond its own goal needs to
/// change (spec 8.3).
///
/// The raiser names a kind of situation, not a destination. The harness
/// resolves it to a receiver, recorded in a [`SignalResolution`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    /// The signal's id.
    pub id: SignalId,
    /// The kind of situation.
    pub kind: SignalKind,
    /// The attempt that raised the signal.
    pub raised_by: AttemptId,
    /// What was found, and what a suitable receiver looks like.
    pub payload_ref: ObjectRef,
    /// An explicit target, if the raiser named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_receiver: Option<AttemptId>,
    /// The event that recorded the signal.
    pub defined_by: EventRef,
}

/// A scope's declaration of signal kinds it is well placed to receive
/// (spec 8.3).
///
/// A hint is not an exclusive handler. Any attempt can receive any signal;
/// a resolver treats a matching hint as strong evidence, and the direct
/// parent receives by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalHint {
    /// The signal kinds the scope is well placed to receive.
    pub kinds: Vec<SignalKind>,
    /// When and why, if given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_ref: Option<ObjectRef>,
}

impl SignalHint {
    /// Whether this hint names `kind`.
    #[must_use]
    pub fn matches(&self, kind: &SignalKind) -> bool {
        self.kinds.contains(kind)
    }
}

/// One attempt a resolver considered as a signal's receiver (spec 8.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsideredAttempt {
    /// The attempt considered.
    pub attempt_id: AttemptId,
    /// Whether the attempt's scope hints at the signal's kind.
    pub hint_matched: bool,
    /// Whether the resolver chose this attempt.
    pub chosen: bool,
    /// Why, if a reason was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_ref: Option<ObjectRef>,
}

/// What a signal resolution decided (spec 8.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolutionVerdict {
    /// Unwind to a receiver: the ordinary case. Every attempt above the
    /// receiver closes.
    UnwindTo {
        /// The attempt that receives the signal.
        receiver: AttemptId,
    },
    /// The enclosing goals survive what was found. Guidance is appended and
    /// the raiser continues.
    Resume {
        /// The guidance appended for the raiser.
        guidance_ref: ObjectRef,
    },
    /// No attempt will receive the signal. The question goes to the user,
    /// who holds the root goal.
    Escalate,
}

/// The resolution of a signal: the verdict on a raise (spec 8.3).
///
/// The resolver considers attempts from the raiser's parent upward and
/// records each one it considered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalResolution {
    /// The signal resolved.
    pub signal_id: SignalId,
    /// The host rule, reviewing model, or user that resolved it.
    pub resolver: ActorRef,
    /// The policy that produced the resolution.
    pub policy_id: PolicyId,
    /// The attempts considered, from the raiser's parent upward.
    pub considered: Vec<ConsideredAttempt>,
    /// What was decided.
    pub verdict: ResolutionVerdict,
    /// The event that recorded the resolution.
    pub defined_by: EventRef,
}

/// What an unwind step releases from a closing attempt (spec 8.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Released {
    /// Grants scoped to the attempt.
    pub grants: Vec<GrantId>,
    /// Capabilities loaded inside the attempt's region.
    pub capabilities: Vec<ObjectRef>,
}

/// The host's step for one attempt closed by an unwind (spec 8.3).
///
/// Steps run from the raiser outward and are recorded in the transition.
/// By default they involve no model call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwindStep {
    /// The attempt closed.
    pub attempt_id: AttemptId,
    /// Session-retained entries and flagged notes passed along.
    pub carried: Vec<EntryRef>,
    /// What happened to each operation anchored to the attempt (spec 12.2).
    pub operations: Vec<OperationDisposition>,
    /// The grants and capabilities released.
    pub released: Released,
    /// A model-authored note, if policy asked for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contribution_ref: Option<ObjectRef>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::id::{EventId, IdGen, SequentialIdGen, SessionId};
    use crate::testing::round_trip;

    fn event_ref(ids: &SequentialIdGen) -> EventRef {
        let session_id: SessionId = ids.next_id();
        let event_id: EventId = ids.next_id();
        EventRef {
            session_id,
            event_id,
        }
    }

    fn policy() -> PolicyId {
        PolicyId::new("review.default", 1).expect("policy id")
    }

    #[test]
    fn proposal_round_trips_every_kind_and_surface() {
        let ids = SequentialIdGen::new();
        let kinds = [
            (ProposalKind::Enter, "enter"),
            (ProposalKind::Finish, "finish"),
            (ProposalKind::Raise, "raise"),
            (ProposalKind::Succeed, "succeed"),
            (ProposalKind::Retry, "retry"),
            (ProposalKind::Rewind, "rewind"),
            (ProposalKind::Fold, "fold"),
            (ProposalKind::Disposition, "disposition"),
        ];
        let surfaces = [
            (ProposalSurface::ToolCall, "tool_call"),
            (ProposalSurface::InlineMarkup, "inline_markup"),
            (ProposalSurface::Host, "host"),
        ];
        for (kind, kind_text) in kinds {
            for (surface, surface_text) in surfaces {
                let proposal = Proposal {
                    id: ids.next_id(),
                    kind,
                    proposed_by: ActorRef::User,
                    surface,
                    attempt_id: Some(ids.next_id()),
                    body_ref: ObjectRef::of(b"body"),
                    informed_by: Some(InformedBy {
                        pressure: Some(event_ref(&ids)),
                        outstanding_operations: vec![ids.next_id()],
                    }),
                    defined_by: event_ref(&ids),
                };
                let json = round_trip(&proposal);
                assert_eq!(json["kind"], json!(kind_text));
                assert_eq!(json["surface"], json!(surface_text));
            }
        }
    }

    #[test]
    fn informed_by_always_lists_outstanding_operations() {
        let json = round_trip(&InformedBy::default());
        assert_eq!(json, json!({ "outstanding_operations": [] }));
    }

    #[test]
    fn a_scope_status_is_recognized_by_its_recorded_sources() {
        let ids = SequentialIdGen::new();
        let status = ScopeStatus {
            attempt_id: ids.next_id(),
            content_ref: ObjectRef::of(b"message"),
            informed_by_ref: ObjectRef::of(b"facts"),
        };
        let outstanding: [OperationId; 2] = [ids.next_id(), ids.next_id()];
        // The digest is the one that recorded sessions hold.
        let marker = "blake3:c7e523aeddda84ffb38b808093742d0547d35a61253fc7adf676ce0208de5d34";
        let object = |digest: &str| json!({ "type": "object", "object": digest });
        for outstanding in [&outstanding[..0], &outstanding] {
            let body = status.into_body(outstanding.iter().copied());
            let mut sources = vec![object(marker), object(&status.informed_by_ref.to_string())];
            sources.extend(
                outstanding
                    .iter()
                    .map(|id| json!({ "type": "operation", "operation_id": id })),
            );
            assert_eq!(
                round_trip(&body),
                json!({
                    "kind": "content",
                    "content_ref": status.content_ref,
                    "source_refs": sources,
                    "origin_attempt_id": status.attempt_id,
                })
            );
            assert_eq!(ScopeStatus::of(&body), Some(status));
        }

        // The same message is no status when another source comes first, when
        // the facts are missing or when it names no attempt.
        let [first, second] = [ScopeStatus::MARKER, b"facts"].map(|bytes| SourceRef::Object {
            object: ObjectRef::of(bytes),
        });
        for (source_refs, origin_attempt_id) in [
            (vec![], Some(status.attempt_id)),
            (vec![first.clone()], Some(status.attempt_id)),
            (vec![second.clone(), first.clone()], Some(status.attempt_id)),
            (vec![first, second], None),
        ] {
            let body = EntryBody::Content {
                content_ref: status.content_ref,
                source_refs,
                origin_attempt_id,
                protocol_group_id: None,
            };
            assert_eq!(ScopeStatus::of(&body), None, "{body:?}");
        }
    }

    #[test]
    fn verdict_round_trips_every_mode_and_decision() {
        let ids = SequentialIdGen::new();
        for (mode, mode_text) in [
            (ApprovalMode::Manual, "manual"),
            (ApprovalMode::AcceptAll, "accept_all"),
            (ApprovalMode::Auto, "auto"),
        ] {
            for (decision, decision_text) in [
                (Decision::Accept, "accept"),
                (Decision::AcceptModified, "accept_modified"),
                (Decision::Reject, "reject"),
                (Decision::Escalate, "escalate"),
            ] {
                let verdict = Verdict {
                    proposal_id: ids.next_id(),
                    mode,
                    decided_by: ActorRef::Harness,
                    policy_id: policy(),
                    decision,
                    reason_ref: None,
                    defined_by: event_ref(&ids),
                };
                let json = round_trip(&verdict);
                assert_eq!(json["mode"], json!(mode_text));
                assert_eq!(json["decision"], json!(decision_text));
                assert!(json.get("reason_ref").is_none());
            }
        }
    }

    #[test]
    fn signal_kind_keeps_unknown_values() {
        let known: SignalKind = serde_json::from_value(json!("goal_moot")).expect("known kind");
        assert_eq!(known, SignalKind::GOAL_MOOT);
        assert!(known.is_known());

        let unknown: SignalKind =
            serde_json::from_value(json!("budget_exhausted")).expect("unknown kind");
        assert!(!unknown.is_known());
        assert_eq!(unknown.as_str(), "budget_exhausted");
        assert_eq!(
            serde_json::to_value(&unknown).expect("serialize"),
            json!("budget_exhausted")
        );
        assert_eq!(SignalKind::from("budget_exhausted"), unknown);
        assert_eq!(unknown.to_string(), "budget_exhausted");
    }

    #[test]
    fn signal_and_hint_round_trip() {
        let ids = SequentialIdGen::new();
        let signal = Signal {
            id: ids.next_id(),
            kind: SignalKind::new("custom_kind"),
            raised_by: ids.next_id(),
            payload_ref: ObjectRef::of(b"found"),
            requested_receiver: Some(ids.next_id()),
            defined_by: event_ref(&ids),
        };
        let json = round_trip(&signal);
        assert_eq!(json["kind"], json!("custom_kind"));

        let hint = SignalHint {
            kinds: vec![SignalKind::PREMISE_INVALID, SignalKind::new("other")],
            note_ref: Some(ObjectRef::of(b"why")),
        };
        round_trip(&hint);
        assert!(hint.matches(&SignalKind::PREMISE_INVALID));
        assert!(hint.matches(&SignalKind::new("other")));
        assert!(!hint.matches(&SignalKind::NEEDS_DECISION));
    }

    #[test]
    fn resolution_round_trips_every_verdict() {
        let ids = SequentialIdGen::new();
        let receiver: AttemptId = ids.next_id();
        let verdicts = [
            (ResolutionVerdict::UnwindTo { receiver }, "unwind_to"),
            (
                ResolutionVerdict::Resume {
                    guidance_ref: ObjectRef::of(b"carry on"),
                },
                "resume",
            ),
            (ResolutionVerdict::Escalate, "escalate"),
        ];
        for (verdict, text) in verdicts {
            let resolution = SignalResolution {
                signal_id: ids.next_id(),
                resolver: ActorRef::Harness,
                policy_id: policy(),
                considered: vec![ConsideredAttempt {
                    attempt_id: receiver,
                    hint_matched: true,
                    chosen: true,
                    reason_ref: None,
                }],
                verdict,
                defined_by: event_ref(&ids),
            };
            let json = round_trip(&resolution);
            assert_eq!(json["verdict"]["type"], json!(text));
        }
        let json = serde_json::to_value(ResolutionVerdict::UnwindTo { receiver }).expect("json");
        assert_eq!(json["receiver"], json!(receiver.to_string()));
    }

    #[test]
    fn unwind_step_round_trips() {
        let ids = SequentialIdGen::new();
        let session_id: SessionId = ids.next_id();
        let step = UnwindStep {
            attempt_id: ids.next_id(),
            carried: vec![EntryRef {
                session_id,
                entry_id: ids.next_id(),
            }],
            operations: Vec::new(),
            released: Released {
                grants: vec![ids.next_id()],
                capabilities: vec![ObjectRef::of(b"skill")],
            },
            contribution_ref: None,
        };
        let json = round_trip(&step);
        assert_eq!(
            json["released"]["capabilities"].as_array().map(Vec::len),
            Some(1)
        );
    }
}
