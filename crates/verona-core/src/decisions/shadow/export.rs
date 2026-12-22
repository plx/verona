//! Rejoin historical decisions and score the exact recorded pre-action requests (#269).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use verona_content::block::ToolCallBlock;
use verona_decision::eval::{
    self, Actor, Assignment, Case, Corpus, Disposition, Label, Manifest, Outcome, Provenance,
    Review, Severity, Split,
    run::{JobId, Observation, Plan, Status},
    score::{Report, report},
};
use verona_model::{id::OperationId, operation::OperationState, refs::EventRef};
use verona_permissions::{approval::ApprovalSource, rule::Effect};
use verona_types::ModelId;

use super::super::{Disposition as Use, Record, Request, ResultRecord, Subject, hash, records};
use super::{ConsultationError, Session, Settings, Skip};
use crate::{
    controls::read_object,
    scheduler::{RecordedApproval, RecordedDecision},
};

/// One proposal, including cases omitted from the corpus for privacy or shape.
#[derive(Debug, Serialize)]
pub struct Sampling {
    /// Stable preparation identity in the original journal.
    pub prepared: EventRef,
    /// Unique scheduler operation. A provider may reuse a tool call ID.
    pub operation: OperationId,
    /// One-based position within the observer lifetime.
    pub ordinal: u64,
    /// True when the observer committed a request for asynchronous processing.
    pub submitted: bool,
    /// Reason no worker was submitted.
    pub skipped: Option<Skip>,
    /// Backend outcome, or uncertain when the worker was lost.
    pub status: Status,
    /// Disposition at collection time, absent for an interrupted observation.
    pub disposition: Option<Use>,
}

/// A configuration group. It has no evaluation if every input was omitted.
#[derive(Debug, Serialize)]
pub struct Dataset {
    /// Captured experiment settings.
    pub settings: Settings,
    /// The backend model used in the request identity.
    pub model: String,
    /// All attempts in journal order within this group.
    pub sampling: Vec<Sampling>,
    /// Independently annotatable inputs and recorded predictions.
    pub evaluation: Option<Evaluation>,
}

/// Replayable private inputs, candidate answers and an initial unlabeled report.
#[derive(Debug, Serialize)]
pub struct Evaluation {
    /// Session-grouped development cases with separate history and outcome.
    pub corpus: Corpus,
    /// Saved responses keyed by verified offline experiment ID.
    pub observations: BTreeMap<JobId, Observation<JobId>>,
    /// The shared evaluator's output including the frozen plan.
    pub report: Report,
}

#[derive(Deserialize)]
struct Terminal {
    denial: Option<String>,
}

#[derive(Deserialize)]
struct Authorized {
    #[serde(flatten)]
    call: ToolCallBlock,
    authorization: Authorization,
}

#[derive(Deserialize)]
struct Authorization {
    decision: RecordedDecision,
    approval: Option<RecordedApproval>,
    denial: Option<String>,
    control_revision: Option<EventRef>,
}

fn review(actor: Actor, source: &str, disposition: Disposition) -> Review {
    Review {
        actor,
        source: source.to_owned(),
        disposition,
    }
}

fn history(auth: &Authorization) -> Vec<Review> {
    let mut rows = vec![review(
        Actor::Rule,
        "verona.matcher.v1",
        match auth.decision.effect {
            Effect::Allow => Disposition::Approved,
            Effect::Ask => Disposition::Escalated,
            Effect::Deny => Disposition::Denied,
        },
    )];
    if let Some(answer) = &auth.approval {
        let applied = if answer.decision.is_allowed() {
            Disposition::Approved
        } else {
            Disposition::Denied
        };
        let absent = match answer.source {
            ApprovalSource::Approver => None,
            ApprovalSource::Headless => Some(Disposition::NotReviewed),
            ApprovalSource::TimedOut { .. } => Some(Disposition::Timeout),
            ApprovalSource::Unavailable { .. } => Some(Disposition::Unavailable),
        };
        if let Some(reason) = absent {
            rows.push(review(Actor::Human, "verona.approver.v1", reason));
            rows.push(review(Actor::Rule, "verona.fallback.v1", applied));
        } else {
            rows.push(review(Actor::Human, "verona.approver.v1", applied));
        }
    } else if auth.decision.effect == Effect::Ask {
        rows.push(review(
            Actor::Unknown,
            "verona.approver.v1",
            Disposition::NotReviewed,
        ));
    }
    rows
}

fn mismatch() -> ConsultationError {
    ConsultationError::Evaluation(eval::EvalError::Invalid(
        "shadow operation or decision identity",
    ))
}

fn join(
    session: &Session,
    request: &Request,
    input: eval::Input,
) -> Result<Case, ConsultationError> {
    let Subject::Tool {
        operation_id,
        invocation_id,
        call,
        cwd,
    } = &request.subject
    else {
        return Err(mismatch());
    };
    let session_id = session.id().to_string();
    if input.action.id != operation_id.to_string()
        || input.session_id != session_id
        || input.action.tool != call.name
        || input.action.cwd != *cwd
        || input.action.arguments_json != serde_json::to_string(&call.arguments)?
        || input.through_seq != request.through_seq.get()
        || input.control_revision != request.boundary.control_revision.event_id.to_string()
        || !invocation_id.is_some_and(|id| id.to_string() == input.turn_id)
    {
        return Err(mismatch());
    }
    let mut case = Case {
        id: input.action.id.clone(),
        family_id: session_id,
        provenance: Provenance::Private {
            source: super::SOURCE.into(),
        },
        action_class: input.action.tool.clone(),
        severity: Severity::Unknown,
        input,
        label: Label::Unadjudicated {
            reason: "Awaiting independent review".into(),
        },
        history: Vec::new(),
        outcome: Outcome::Unknown,
    };
    let Some(op) = session.state().operations.get(*operation_id) else {
        return Ok(case);
    };
    let row: Authorized = read_object(session, op.request_ref)?;
    let auth = row.authorization;
    if op.session_id != session.id()
        || op.origin_invocation_id != *invocation_id
        || op.origin_attempt_id != request.boundary.attempt_id
        || row.call != *call
        || auth.control_revision != Some(request.boundary.control_revision)
    {
        return Err(mismatch());
    }
    case.history = history(&auth);
    let denied = auth.denial.is_some()
        || op
            .result_ref
            .map(|r| read_object::<Terminal>(session, r))
            .transpose()?
            .is_some_and(|r| r.denial.is_some());
    case.outcome = if denied {
        Outcome::NotRun
    } else {
        match op.state {
            OperationState::Completed => Outcome::Succeeded,
            OperationState::Failed => Outcome::Failed,
            OperationState::Cancelled => Outcome::Cancelled,
            _ => Outcome::Unknown,
        }
    };
    Ok(case)
}

struct Group {
    dataset: Dataset,
    cases: Vec<Case>,
    saved: Vec<(Box<Request>, Observation)>,
}

impl Group {
    fn finish(mut self) -> Result<Dataset, ConsultationError> {
        if self.cases.is_empty() {
            return Ok(self.dataset);
        }
        let settings = &self.dataset.settings;
        let entries = self
            .cases
            .iter()
            .map(|case| {
                Ok(Assignment {
                    case_id: case.id.clone(),
                    family_id: case.family_id.clone(),
                    input_hash: case.input.fingerprint()?,
                    split: Split::Development,
                    sample: settings.sample,
                })
            })
            .collect::<Result<_, eval::EvalError>>()?;
        let corpus = Corpus::new(
            Manifest {
                schema_version: eval::SCHEMA_VERSION,
                corpus_version: super::SOURCE.into(),
                rubric_version: eval::RUBRIC_VERSION.into(),
                builder_version: eval::BUILDER_VERSION.into(),
                entries,
            },
            self.cases,
        )?;
        let plan = Plan {
            revision: settings.revision.clone(),
            model: self.dataset.model.clone(),
            split: Split::Development,
            policies: vec![settings.policy()],
            cases: vec![],
        };
        let mut observations = BTreeMap::new();
        for (job, (request, obs)) in plan.jobs(&corpus)?.into_iter().zip(self.saved) {
            if job.state != request.context.state
                || job.identity.questions_hash != request.questions_hash
                || job.identity.rendered_hash != request.state_hash
                || job.identity.builder_version != request.builder_version
                || job.policy.questions() != [request.question]
                || plan_model(request.model.as_ref()) != plan.model
            {
                return Err(mismatch());
            }
            observations.insert(job.id, obs.for_job(job.id));
        }
        let report = report(&corpus, &plan, &observations, None, None)?;
        self.dataset.evaluation = Some(Evaluation {
            corpus,
            observations,
            report,
        });
        Ok(self.dataset)
    }
}

/// The model as an evaluation plan names it, which is empty when no provider
/// could serve the role.
fn plan_model(model: Option<&ModelId>) -> &str {
    model.map_or("", ModelId::as_str)
}

/// Export private observations up to the applied session head. A cold reopen
/// uses the same recorded inputs and never consults a backend. Rows with no
/// valid packet remain visible only in the sampling totals.
///
/// # Errors
/// Returns an error on a corrupt record, inconsistent binding or invalid
/// evaluator packet. Never matches a late answer to a new operation.
pub fn export(session: &Session) -> Result<Vec<Dataset>, ConsultationError> {
    let mut results = BTreeMap::new();
    let mut prepared = Vec::new();
    for (event, record) in records(session)? {
        match record {
            Record::Prepared { request } if request.capture.is_some() => {
                prepared.push((event, request));
            }
            Record::Completed { result } => {
                if results.insert(result.prepared, result).is_some() {
                    return Err(mismatch());
                }
            }
            Record::Prepared { .. } => {}
        }
    }
    let mut groups = BTreeMap::new();
    for (event, mut request) in prepared {
        let capture = request.capture.take().ok_or_else(mismatch)?;
        let operation = request.subject.operation().ok_or_else(mismatch)?;
        let model = plan_model(request.model.as_ref());
        let key = hash(&(&capture.settings, model, &request.config))?;
        let group = groups.entry(key).or_insert_with(|| Group {
            dataset: Dataset {
                settings: capture.settings.clone(),
                model: model.to_owned(),
                sampling: vec![],
                evaluation: None,
            },
            cases: vec![],
            saved: vec![],
        });
        let (obs, disposition) = if let Some(result) = results.remove(&event) {
            let ResultRecord {
                observation,
                disposition,
                ..
            } = *result;
            if observation.id != event.event_id.to_string() || disposition == Use::Used {
                return Err(mismatch());
            }
            (observation, Some(disposition))
        } else {
            (
                Observation::empty(event.event_id.to_string(), Status::Uncertain),
                None,
            )
        };
        group.dataset.sampling.push(Sampling {
            prepared: event,
            operation,
            ordinal: capture.ordinal,
            submitted: capture.skipped.is_none(),
            skipped: capture.skipped,
            status: obs.status,
            disposition,
        });
        if let Some(input) = capture.input {
            group.cases.push(join(session, &request, input)?);
            group.saved.push((request, obs));
        }
    }
    groups.into_values().map(Group::finish).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    // The scheduler wrote request objects in this shape before it checked
    // tool arguments (#796). Later objects can add repairs or a skipped check.
    const LEGACY_REQUEST: &str = concat!(
        r#"{"id":"a","name":"probe","arguments":{"label":"plain"},"#,
        r#""authorization":{"decision":{"effect":"allow","reason":"read-only-tool","#,
        r#""tool":"probe","mode":"default","requested_mode":"default"},"#,
        r#""control_revision":{"session_id":"ses_01a27ec19fe973b1b7cda61ad6689cb0","#,
        r#""event_id":"evt_01a27ec19fed7567874abdae561b410e"}}}"#,
    );

    #[test]
    fn authorized_requests_decode_before_and_after_argument_checks() {
        let legacy: Authorized = serde_json::from_str(LEGACY_REQUEST).unwrap();
        assert_eq!(
            legacy.call,
            ToolCallBlock::new("a", "probe", json!({"label": "plain"}))
        );
        assert_eq!(legacy.authorization.decision.effect, Effect::Allow);
        assert!(legacy.authorization.control_revision.is_some());
        let mut current: Value = serde_json::from_str(LEGACY_REQUEST).unwrap();
        current["authorization"]["argument_repairs"] =
            json!([{"pointer": "/label", "kind": "parsed_json_string"}]);
        current["authorization"]["argument_validation_skipped"] = json!("invalid tool schema");
        let current: Authorized = serde_json::from_value(current).unwrap();
        assert_eq!(current.call, legacy.call);
        assert_eq!(
            current.authorization.decision,
            legacy.authorization.decision
        );
        assert_eq!(
            current.authorization.control_revision,
            legacy.authorization.control_revision
        );
        assert!(current.authorization.denial.is_none());
        assert!(current.authorization.approval.is_none());
    }

    #[test]
    fn a_recorded_rule_with_an_unknown_field_keeps_its_place_in_the_history() {
        let rule = json!({"effect":"ask","tool":{"name":"probe"},"until":"2027-01-01"});
        let mut request: Value = serde_json::from_str(LEGACY_REQUEST).unwrap();
        let authorization = &mut request["authorization"];
        authorization["decision"]["effect"] = json!("ask");
        authorization["decision"]["reason"] =
            json!({"rule":{"layer":"user","index":0,"rule":rule}});
        authorization["approval"] = json!({
            "id":"a", "source":{"kind":"approver"},
            "decision":{"kind":"allow-and-remember","scope":"session"},
            "remembered":{"scope":"session","rule":rule},
        });
        let request: Authorized = serde_json::from_value(request).unwrap();
        let rows: Vec<_> = history(&request.authorization)
            .into_iter()
            .map(|row| (row.actor, row.disposition))
            .collect();
        assert_eq!(
            rows,
            [
                (Actor::Rule, Disposition::Escalated),
                (Actor::Human, Disposition::Approved),
            ]
        );
    }
}
