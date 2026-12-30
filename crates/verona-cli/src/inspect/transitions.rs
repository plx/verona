//! Session-local transition history, with the facts as of each commit (#667).

use super::{ProjectDataPaths, replay_through, write_json};
use anyhow::{Context, Result};
use serde::Serialize;
use std::{fmt::Display, io::Write};
use verona_model::{
    apply::{AnyEvent, Payload},
    id::{AttemptId, CheckpointId, EventId, PolicyId, ProposalId, Seq, SessionId, SignalId},
    policy::TransitionCost,
    revision::{ContextRevision, Trigger},
    state::SessionState,
    transition::{LifecycleDecision, TransitionClass, TransitionOperation},
};
use verona_types::escape::Escaped;

#[derive(Serialize)]
struct History {
    session_id: SessionId,
    as_of_seq: Seq,
    transitions: Vec<Change>,
}

#[derive(Serialize)]
struct Change {
    seq: Seq,
    event_id: EventId,
    operation: TransitionOperation,
    class: TransitionClass,
    revision: ContextRevision,
    opened: Vec<AttemptId>,
    closed: Vec<AttemptId>,
    policy_id: Option<PolicyId>,
    decision: Option<Decision>,
    trigger: Option<Trigger>,
    checkpoint: Option<CheckpointId>,
    cost: Option<TransitionCost>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Decision {
    Embedded {
        proposal_id: ProposalId,
        policy_id: PolicyId,
    },
    Recorded {
        proposal_id: ProposalId,
        policy_id: Option<PolicyId>,
    },
    Signal {
        signal_id: SignalId,
        policy_id: Option<PolicyId>,
    },
}

impl Decision {
    // Look up the accepted verdict or resolution at the transition, while
    // replay is there. A later record must never annotate an earlier view.
    fn at(state: &SessionState, decision: &LifecycleDecision) -> Self {
        match decision {
            LifecycleDecision::Embedded { proposal, verdict } => Self::Embedded {
                proposal_id: proposal.id,
                policy_id: verdict.policy_id.clone(),
            },
            LifecycleDecision::Recorded { proposal_id } => Self::Recorded {
                proposal_id: *proposal_id,
                policy_id: state
                    .context
                    .proposal(*proposal_id)
                    .and_then(|p| p.verdict.as_ref())
                    .map(|v| v.policy_id.clone()),
            },
            LifecycleDecision::Signal { signal_id } => Self::Signal {
                signal_id: *signal_id,
                policy_id: state
                    .signals
                    .get(*signal_id)
                    .and_then(|s| s.resolution.as_ref())
                    .map(|r| r.policy_id.clone()),
            },
        }
    }
}

pub(super) fn show(
    out: &mut impl Write,
    json: bool,
    project: &ProjectDataPaths,
    session_id: SessionId,
) -> Result<()> {
    let mut transitions = Vec::new();
    let state = replay_through(project, session_id, None, |state, event| {
        let AnyEvent::Known(event) = event else {
            return;
        };
        let Payload::ContextTransitionCommitted(t) = &event.data else {
            return;
        };
        transitions.push(Change {
            seq: event.seq,
            event_id: event.id,
            operation: t.operation,
            class: t.class,
            revision: t.revision.clone(),
            opened: t.opened.iter().map(|a| a.id).collect(),
            closed: t.closed.iter().map(|c| c.attempt_id).collect(),
            policy_id: event.attribution.as_ref().and_then(|a| a.policy_id.clone()),
            decision: t.decision.as_ref().map(|d| Decision::at(state, d)),
            trigger: t.trigger.clone(),
            checkpoint: t.checkpoint,
            cost: t.cost.clone(),
        });
    })?;
    let as_of_seq = state
        .applied_through_seq
        .context("session has no recorded events")?;
    if json {
        return write_json(
            out,
            &History {
                session_id,
                as_of_seq,
                transitions,
            },
        );
    }
    writeln!(out, "Session {session_id}  through event {as_of_seq}")?;
    if transitions.is_empty() {
        writeln!(out, "No context transitions recorded.")?;
    }
    for change in &transitions {
        change.write(out)?;
    }
    Ok(())
}

fn optional(value: Option<impl Display>) -> String {
    value.map_or_else(|| "none".into(), |v| v.to_string())
}

// Use the same names as the journal and JSON, including dotted operations.
fn name(value: impl Serialize) -> Result<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .context("expected a transition name")?
        .to_owned())
}

impl Change {
    fn write(&self, out: &mut impl Write) -> Result<()> {
        let r = &self.revision;
        writeln!(
            out,
            "\n#{}  {}  {}  {}",
            self.seq,
            name(self.operation)?,
            name(self.class)?,
            self.event_id
        )?;
        writeln!(
            out,
            "  Revision {}  previous {}  epoch {}",
            r.id,
            optional(r.previous_head),
            r.epoch_id
        )?;
        writeln!(
            out,
            "  Basis {}  head {}  added {}",
            optional(r.basis),
            optional(r.head),
            r.added.len()
        )?;
        for (label, attempts) in [("Closed", &self.closed), ("Opened", &self.opened)] {
            for id in attempts {
                writeln!(out, "  {label} {id}")?;
            }
        }
        if let Some(policy) = &self.policy_id {
            writeln!(out, "  Transition policy {policy}")?;
        }
        if let Some(decision) = &self.decision {
            match decision {
                Decision::Embedded {
                    proposal_id,
                    policy_id,
                } => writeln!(out, "  Embedded proposal {proposal_id}  policy {policy_id}")?,
                Decision::Recorded {
                    proposal_id,
                    policy_id,
                } => writeln!(
                    out,
                    "  Recorded proposal {proposal_id}  policy {}",
                    optional(policy_id.as_ref())
                )?,
                Decision::Signal {
                    signal_id,
                    policy_id,
                } => writeln!(
                    out,
                    "  Signal {signal_id}  policy {}",
                    optional(policy_id.as_ref())
                )?,
            }
        }
        if let Some(trigger) = &self.trigger {
            writeln!(out, "  Trigger {}", Escaped::line(trigger.kind.as_str()))?;
        }
        if let Some(id) = self.checkpoint {
            writeln!(out, "  Checkpoint {id}")?;
        }
        if let Some(cost) = &self.cost {
            writeln!(
                out,
                "  Estimated tokens billed again {}  dropped provider-bound entries {}",
                cost.tokens_billed_again,
                cost.bound_content_dropped.len()
            )?;
        } else if self.class != TransitionClass::Extend {
            writeln!(out, "  Cost not recorded")?;
        }
        Ok(())
    }
}
