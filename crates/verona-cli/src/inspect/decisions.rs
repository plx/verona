//! Lifecycle decisions at a committed journal position (spec 7, 8.3, 16, #704).

use super::{ProjectDataPaths, reading, session_reader, write_json};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;
use std::{collections::BTreeMap, fmt, io::Write};
use verona_core::api::SessionReader;
use verona_model::{
    apply::{AnyEvent, Payload},
    id::{
        AttemptId, InvocationId, ObjectRef, OperationId, PolicyId, ProposalId, Seq, SessionId,
        SignalId,
    },
    proposal::{
        ApprovalMode, Decision, ProposalKind, ProposalSurface, ResolutionVerdict, SignalKind,
    },
    refs::{ActorRef, EventRef},
    state::SessionState,
};

#[derive(Serialize)]
struct Decisions {
    session_id: SessionId,
    as_of_seq: Seq,
    proposals: Vec<ProposalRow>,
    signals: Vec<SignalRow>,
}

#[derive(Serialize)]
struct ProposalRow {
    proposal_id: ProposalId,
    kind: ProposalKind,
    proposed_by: Actor,
    surface: ProposalSurface,
    attempt_id: Option<AttemptId>,
    body_ref: ObjectRef,
    informed_by: Option<Inputs>,
    defined_by: Event,
    verdict: Option<Verdict>,
    committed_by: Option<Event>,
}

#[derive(Serialize)]
struct Inputs {
    pressure: Option<Event>,
    outstanding_operations: Vec<OperationId>,
}

#[derive(Serialize)]
struct Verdict {
    decision: Decision,
    decided_by: Actor,
    mode: ApprovalMode,
    policy_id: PolicyId,
    reason_ref: Option<ObjectRef>,
    defined_by: Event,
}

#[derive(Serialize)]
struct SignalRow {
    signal_id: SignalId,
    kind: String,
    raised_by: AttemptId,
    requested_receiver: Option<AttemptId>,
    payload_ref: ObjectRef,
    defined_by: Event,
    resolution: Option<Resolution>,
    carried_out_by: Option<Event>,
}

#[derive(Serialize)]
struct Resolution {
    resolver: Actor,
    policy_id: PolicyId,
    verdict: ResolutionVerdict,
    defined_by: Event,
}

#[derive(Serialize)]
struct Event {
    #[serde(flatten)]
    reference: EventRef,
    seq: Option<Seq>,
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(seq) = self.seq {
            write!(f, "{seq}  ")?;
        }
        self.reference.event_id.fmt(f)
    }
}

// External names and unknown actor payloads are open-ended. Keep typed links
// for the actors that have one without copying arbitrary journal text.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Actor {
    User,
    Model { invocation_id: Option<InvocationId> },
    Harness,
    Command { template_ref: ObjectRef },
    Session { session_id: SessionId },
    External,
    Unknown,
}

impl From<&ActorRef> for Actor {
    fn from(actor: &ActorRef) -> Self {
        match *actor {
            ActorRef::User => Self::User,
            ActorRef::Model { invocation_id } => Self::Model { invocation_id },
            ActorRef::Harness => Self::Harness,
            ActorRef::Command { template_ref } => Self::Command { template_ref },
            ActorRef::Session { session_id } => Self::Session { session_id },
            ActorRef::External { .. } => Self::External,
            ActorRef::Unknown(_) => Self::Unknown,
        }
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User => f.write_str("user"),
            Self::Model {
                invocation_id: Some(id),
            } => write!(f, "model {id}"),
            Self::Model {
                invocation_id: None,
            } => f.write_str("model"),
            Self::Harness => f.write_str("harness"),
            Self::Command { template_ref } => write!(f, "command {template_ref}"),
            Self::Session { session_id } => write!(f, "session {session_id}"),
            Self::External => f.write_str("external"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

pub(super) fn show(
    out: &mut impl Write,
    json: bool,
    project: &ProjectDataPaths,
    session_id: SessionId,
    through: Option<Seq>,
) -> Result<()> {
    let reader = session_reader(project, session_id)?;
    let head = reader.head()?;
    let at = through.unwrap_or(head);
    ensure!(
        at != Seq::ZERO && at <= head,
        "session {session_id} has no event at sequence {at}"
    );
    // A malformed event can contain private data in the decoder diagnostic.
    #[expect(
        clippy::map_err_ignore,
        reason = "the decoder's error can quote private data of a malformed event"
    )]
    let view = Decisions::read(&reader, at)
        .map_err(|_| anyhow!("cannot read session {session_id} through event {at}"))
        .with_context(|| reading(project, session_id))?;
    if json {
        write_json(out, &view)
    } else {
        view.write(out)
    }
}

impl Decisions {
    fn read(reader: &SessionReader, through: Seq) -> Result<Self> {
        // Reduce one validated prefix, indexing decisions and their inputs so
        // their positions can be passed back to --through. The reducer determines
        // which verdict or resolution was current, including embedded ones.
        let mut state = SessionState::default();
        let mut positions = BTreeMap::new();
        for row in reader.events(Seq::ZERO, through)? {
            let event = AnyEvent::from_raw(row)?;
            state.apply(&event)?;
            if let AnyEvent::Known(event) = &event {
                let relevant = match &event.data {
                    Payload::PressureMeasured(_)
                    | Payload::ProposalRecorded(_)
                    | Payload::VerdictRecorded(_)
                    | Payload::SignalRaised(_)
                    | Payload::SignalResolved(_) => true,
                    Payload::ContextTransitionCommitted(t) => t.decision.is_some(),
                    _ => false,
                };
                if relevant {
                    positions.insert(event.event_ref(), event.seq);
                }
            }
        }
        let event = |reference| Event {
            reference,
            seq: positions.get(&reference).copied(),
        };
        let proposals = state
            .context
            .proposals()
            .map(|row| {
                let p = &row.proposal;
                ProposalRow {
                    proposal_id: p.id,
                    kind: p.kind,
                    proposed_by: Actor::from(&p.proposed_by),
                    surface: p.surface,
                    attempt_id: p.attempt_id,
                    body_ref: p.body_ref,
                    informed_by: p.informed_by.as_ref().map(|inputs| Inputs {
                        pressure: inputs.pressure.map(event),
                        outstanding_operations: inputs.outstanding_operations.clone(),
                    }),
                    defined_by: event(p.defined_by),
                    verdict: row.verdict.as_ref().map(|v| Verdict {
                        decision: v.decision,
                        decided_by: Actor::from(&v.decided_by),
                        mode: v.mode,
                        policy_id: v.policy_id.clone(),
                        reason_ref: v.reason_ref,
                        defined_by: event(v.defined_by),
                    }),
                    committed_by: row.committed_by.map(event),
                }
            })
            .collect();
        let signals = state
            .signals
            .iter()
            .map(|row| {
                let s = &row.signal;
                SignalRow {
                    signal_id: s.id,
                    kind: known_kind(&s.kind).into(),
                    raised_by: s.raised_by,
                    requested_receiver: s.requested_receiver,
                    payload_ref: s.payload_ref,
                    defined_by: event(s.defined_by),
                    resolution: row.resolution.as_ref().map(|r| Resolution {
                        resolver: Actor::from(&r.resolver),
                        policy_id: r.policy_id.clone(),
                        verdict: r.verdict.clone(),
                        defined_by: event(r.defined_by),
                    }),
                    carried_out_by: row.carried_out_by.map(event),
                }
            })
            .collect();
        Ok(Self {
            session_id: reader.id(),
            as_of_seq: through,
            proposals,
            signals,
        })
    }

    fn write(&self, out: &mut impl Write) -> Result<()> {
        writeln!(
            out,
            "Session {}  through event {}",
            self.session_id, self.as_of_seq
        )?;
        writeln!(out, "Proposals ({})", self.proposals.len())?;
        for p in &self.proposals {
            writeln!(
                out,
                "  {}  {}  by {}  via {}",
                p.proposal_id,
                name(p.kind)?,
                p.proposed_by,
                name(p.surface)?
            )?;
            if let Some(attempt) = p.attempt_id {
                writeln!(out, "    Attempt {attempt}")?;
            }
            writeln!(out, "    Proposed at {}  body {}", p.defined_by, p.body_ref)?;
            if let Some(inputs) = &p.informed_by {
                if let Some(pressure) = &inputs.pressure {
                    writeln!(out, "    Pressure at {pressure}")?;
                }
                for id in &inputs.outstanding_operations {
                    writeln!(out, "    Outstanding operation {id}")?;
                }
            }
            if let Some(v) = &p.verdict {
                writeln!(
                    out,
                    "    Verdict {}  by {}  mode {}  policy {}",
                    name(v.decision)?,
                    v.decided_by,
                    name(v.mode)?,
                    v.policy_id
                )?;
                writeln!(out, "    Decided at {}", v.defined_by)?;
                if let Some(reason) = v.reason_ref {
                    writeln!(out, "    Reason {reason}")?;
                }
            } else {
                writeln!(out, "    No verdict recorded")?;
            }
            transition(out, p.committed_by.as_ref())?;
        }
        writeln!(out, "Signals ({})", self.signals.len())?;
        for s in &self.signals {
            writeln!(
                out,
                "  {}  {}  raised by {}",
                s.signal_id, s.kind, s.raised_by
            )?;
            writeln!(
                out,
                "    Raised at {}  payload {}",
                s.defined_by, s.payload_ref
            )?;
            if let Some(receiver) = s.requested_receiver {
                writeln!(out, "    Requested receiver {receiver}")?;
            }
            if let Some(r) = &s.resolution {
                match r.verdict {
                    ResolutionVerdict::UnwindTo { receiver } => {
                        writeln!(out, "    Resolution unwind_to  receiver {receiver}")?;
                    }
                    ResolutionVerdict::Resume { guidance_ref } => {
                        writeln!(out, "    Resolution resume  guidance {guidance_ref}")?;
                    }
                    ResolutionVerdict::Escalate => writeln!(out, "    Resolution escalate")?,
                }
                writeln!(
                    out,
                    "    Resolved by {}  policy {}  at {}",
                    r.resolver, r.policy_id, r.defined_by
                )?;
            } else {
                writeln!(out, "    No resolution recorded")?;
            }
            transition(out, s.carried_out_by.as_ref())?;
        }
        Ok(())
    }
}

fn transition(out: &mut impl Write, event: Option<&Event>) -> Result<()> {
    if let Some(event) = event {
        writeln!(out, "    Transition at {event}")?;
    } else {
        writeln!(out, "    No transition recorded")?;
    }
    Ok(())
}

fn name(value: impl Serialize) -> Result<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .context("expected a decision name")?
        .to_owned())
}

fn known_kind(kind: &SignalKind) -> &str {
    if kind.is_known() {
        kind.as_str()
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{prop_assert_eq, proptest};
    use serde_json::json;

    proptest! {
        #[test]
        fn open_values_cannot_add_private_fields_or_terminal_controls(value: String) {
            let kind = SignalKind::new(format!("custom-{value}"));
            prop_assert_eq!(known_kind(&kind), "other");
            let external = ActorRef::External { name: value.clone() };
            let unknown: ActorRef = serde_json::from_value(json!({"type":"future","note":value})).unwrap();
            for (actor, label) in [(&external, "external"), (&unknown, "unknown")] {
                let summary = Actor::from(actor);
                prop_assert_eq!(summary.to_string(), label);
                prop_assert_eq!(serde_json::to_value(summary).unwrap(), json!({"type":label}));
            }
        }
    }
}
