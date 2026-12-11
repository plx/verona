//! Turns a permission-checked tool call into a scope proposal (#113).

use serde_json::{Value, json};
use verona_content::block::{ContentBlock, ToolCallBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::control::ApprovalMode;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, InvocationId, OperationId, PolicyId, ProtocolGroupId};
use verona_model::outcome::{ContractCheck, ContractResult, Elided, Outcome, Projection, Rung};
use verona_model::proposal::{
    Decision, InformedBy, Proposal, ProposalKind, ProposalSurface, Verdict,
};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::scope::{ClosureDisposition, Declaration, Scope, ScopeDraft};
use verona_model::transition::{
    ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, enter, finish,
};
use verona_permissions::approval::{ApprovalFlow, ApprovalRequest};
use verona_permissions::matcher::Reason;
use verona_tools::result::ToolResult;
use verona_tools::tool::Tool;
use verona_tools::validate::CompiledSchema;

use super::{Command, materialize::StoreMaterializer};
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::session::{EventDraft, Session};

pub(crate) struct ScopeCall<'a> {
    pub(crate) command: Command,
    pub(crate) call: &'a ToolCallBlock,
    pub(crate) invocation: InvocationId,
    pub(crate) operation: OperationId,
    pub(crate) group: Option<ProtocolGroupId>,
    pub(crate) checkpoints: &'a [verona_model::revision::ContextCheckpoint],
}

/// A successful lifecycle transition supplies its own context result. Rejections
/// use the scheduler's ordinary native error result alongside the verdict.
pub(crate) struct ScopeAction {
    pub(crate) result: ToolResult,
    pub(crate) events: Vec<EventDraft>,
    pub(crate) replaces_result: bool,
}

pub(super) enum DraftError {
    Refuse(String),
    Engine(LoopError),
}

impl From<crate::session::SessionError> for DraftError {
    fn from(e: crate::session::SessionError) -> Self {
        Self::Engine(e.into())
    }
}

impl From<crate::controls::SettingsError> for DraftError {
    fn from(e: crate::controls::SettingsError) -> Self {
        Self::Engine(e.into())
    }
}

impl From<verona_model::transition::TransitionError> for DraftError {
    fn from(e: verona_model::transition::TransitionError) -> Self {
        Self::Refuse(e.to_string())
    }
}

impl ScopeCall<'_> {
    pub(crate) async fn propose(
        &self,
        session: &Session,
        approvals: &ApprovalFlow,
        refusal: Option<&str>,
        informed_by: Option<InformedBy>,
    ) -> Result<ScopeAction, LoopError> {
        if matches!(self.command, Command::Rewind | Command::Fold)
            && self.call.arguments.get("cut").is_none()
            && refusal.is_none()
        {
            let schema = CompiledSchema::compile(&self.command.input_schema())
                .expect("built-in scope schema");
            let result = match schema.validate(&self.call.arguments) {
                Ok(()) => self.offer_cuts(session)?,
                Err(error) => ToolResult::error(error.to_string()),
            };
            return Ok(ScopeAction {
                result,
                events: Vec::new(),
                replaces_result: false,
            });
        }
        let at = session.event_ref(session.next_id());
        let author = ActorRef::Model {
            invocation_id: Some(self.invocation),
        };
        let top = session.state().context.stack()?.top().map(|f| f.attempt_id);
        let kind = match self.command {
            Command::Enter => ProposalKind::Enter,
            Command::Finish => ProposalKind::Finish,
            Command::Retry => ProposalKind::Retry,
            Command::Rewind => ProposalKind::Rewind,
            Command::Fold => ProposalKind::Fold,
            Command::Raise => ProposalKind::Raise,
        };
        let proposal = Proposal {
            id: session.next_id(),
            kind,
            proposed_by: author.clone(),
            surface: ProposalSurface::ToolCall,
            attempt_id: top,
            body_ref: session.put_json(&self.call.arguments)?,
            informed_by,
            defined_by: at,
        };
        let mode = if self.command == Command::Raise {
            session.state().controls.approval.signal_resolution
        } else {
            session.state().controls.approval.lifecycle_proposal
        };
        let policy_id = session.state().policies.as_ref().map_or_else(
            || PolicyId::new("scope.approval", 1).expect("valid static policy name"),
            |policies| policies.approval.clone(),
        );
        let mut verdict = Verdict {
            proposal_id: proposal.id,
            mode,
            decided_by: ActorRef::Harness,
            policy_id,
            decision: Decision::Accept,
            reason_ref: None,
            defined_by: at,
        };
        let mut refusal = self.review(approvals, &mut verdict, refusal).await;
        if self.command == Command::Raise && refusal.is_none() {
            match self.raise(session, &author, &verdict.decided_by, top) {
                Ok(action) => return Ok(action),
                Err(DraftError::Refuse(message)) => refusal = Some(message),
                Err(DraftError::Engine(e)) => return Err(e),
            }
        }
        if refusal.is_none() {
            let decision = LifecycleDecision::Embedded {
                proposal: Box::new(proposal.clone()),
                verdict: Box::new(verdict.clone()),
            };
            match self.build(session, at, &author, top, decision) {
                Ok((mut transition, result)) => {
                    let mut events = Vec::new();
                    if mode == ApprovalMode::Manual {
                        transition.decision = Some(LifecycleDecision::Recorded {
                            proposal_id: proposal.id,
                        });
                        events = separate_decision(session, proposal, verdict);
                    }
                    events.push(EventDraft::new(
                        at.event_id,
                        ActorRef::Harness,
                        Payload::ContextTransitionCommitted(Box::new(transition)),
                    ));
                    return Ok(ScopeAction {
                        result,
                        events,
                        replaces_result: true,
                    });
                }
                Err(DraftError::Refuse(message)) => refusal = Some(message),
                Err(DraftError::Engine(e)) => return Err(e),
            }
        }
        let reason = refusal.expect("declined or failed scope proposal");
        verdict.decision = Decision::Reject;
        verdict.reason_ref = Some(session.put_json(&reason)?);
        Ok(ScopeAction {
            result: ToolResult::error(&reason),
            events: separate_decision(session, proposal, verdict),
            replaces_result: false,
        })
    }

    async fn review(
        &self,
        approvals: &ApprovalFlow,
        verdict: &mut Verdict,
        refusal: Option<&str>,
    ) -> Option<String> {
        if let Some(message) = refusal {
            return Some(message.to_owned());
        }
        let checked = CompiledSchema::compile(&self.command.input_schema())
            .expect("built-in scope tool schema is valid");
        if let Err(error) = checked.validate(&self.call.arguments) {
            return Some(error.to_string());
        }
        match verdict.mode {
            ApprovalMode::AcceptAll => None,
            ApprovalMode::Auto => {
                Some("This session requires a reviewing model for lifecycle proposals.".into())
            }
            ApprovalMode::Manual => {
                let request = ApprovalRequest {
                    id: verdict.proposal_id.to_string().into(),
                    tool: self.call.name.clone(),
                    summary: self.call.arguments.to_string(),
                    reason: Reason::NotReadOnly,
                    explanation: "The session requires manual approval for scope proposals.".into(),
                    suggested_rule: None,
                };
                let answer = approvals.ask(&request).await;
                if answer.source.is_fallback() {
                    return Some(
                        answer
                            .deny_message()
                            .unwrap_or("Manual scope approval needs a user decision.")
                            .to_owned(),
                    );
                }
                verdict.decided_by = ActorRef::User;
                (!answer.is_allowed()).then(|| {
                    answer
                        .deny_message()
                        .unwrap_or("Scope proposal denied.")
                        .to_owned()
                })
            }
        }
    }

    fn build(
        &self,
        s: &Session,
        at: EventRef,
        author: &ActorRef,
        top: Option<AttemptId>,
        decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        match self.command {
            Command::Enter => self.enter(s, at, author, decision),
            Command::Raise => unreachable!("raises use a signal resolution"),
            Command::Retry => self.retry(s, at, top, decision),
            Command::Rewind | Command::Fold => self.cut(s, at, author, decision),
            Command::Finish => self.finish(
                s,
                at,
                author,
                top.ok_or_else(|| DraftError::Refuse("There is no open scope to finish.".into()))?,
                decision,
            ),
        }
    }

    fn enter(
        &self,
        s: &Session,
        at: EventRef,
        author: &ActorRef,
        decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let args = &self.call.arguments;
        let goal = args["goal"].as_str().expect("validated goal");
        let brief = args.get("brief").and_then(Value::as_str);
        if let Some(schema) = args.get("outcome_contract") {
            CompiledSchema::compile(schema)
                .map_err(|e| DraftError::Refuse(format!("Invalid outcome contract: {e}")))?;
        }
        let attempt_id = s.next_id();
        let handle = format!("a{}", s.state().context.revisions().count() + 1);
        let result = ToolResult::text(format!("Opened {handle}. {}", brief.unwrap_or(goal)));
        let ack = Item::user(vec![
            ToolResultBlock::new(
                self.call.id.clone(),
                vec![ContentBlock::text(result.joined_text())],
            )
            .into(),
        ]);
        let scope = Scope::new(ScopeDraft {
            id: s.next_id(),
            goal_ref: s.put_json(&goal)?,
            goal_brief_ref: brief.map(|v| s.put_json(&v)).transpose()?,
            outcome_contract_ref: args
                .get("outcome_contract")
                .map(|v| s.put_json(v))
                .transpose()?,
            signal_hints: args["signal_hints"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .map(|k| verona_model::proposal::SignalHint {
                    kinds: vec![k.into()],
                    note_ref: None,
                })
                .collect(),
            goal_authority: author.clone(),
            declared: Declaration::Upfront,
            revises: None,
            template_ref: None,
            defined_by: at,
        });
        let transition = enter(
            s.state(),
            Enter {
                expected_head: s.state().head_revision_id,
                revision_id: s.next_id(),
                scope,
                attempt_id,
                marker_id: s.next_id(),
                initial: vec![NewEntry::new(
                    s.next_id(),
                    EntryBody::Content {
                        content_ref: s.put_json(&ack)?,
                        source_refs: vec![SourceRef::Operation {
                            operation_id: self.operation,
                        }],
                        origin_attempt_id: Some(attempt_id),
                        protocol_group_id: self.group,
                    },
                )],
                decision,
                trigger: None,
                defined_by: at,
            },
        )?;
        Ok((transition, result))
    }

    fn finish(
        &self,
        s: &Session,
        at: EventRef,
        author: &ActorRef,
        attempt_id: AttemptId,
        decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let args = &self.call.arguments;
        let attempt = s
            .state()
            .attempts
            .get(attempt_id)
            .expect("open attempt is recorded");
        let scope = s
            .state()
            .scopes
            .get(attempt.scope_id)
            .expect("attempt scope is recorded");
        let structured = args.get("structured");
        let narrative = args.get("narrative").and_then(Value::as_str);
        let mut contract_check = None;
        if let Some(contract_ref) = scope.outcome_contract_ref() {
            let schema: Value = read_object(s, contract_ref)?;
            let contract = CompiledSchema::compile(&schema).map_err(|e| {
                DraftError::Refuse(format!("Invalid recorded outcome contract: {e}"))
            })?;
            contract
                .validate(structured.unwrap_or(&Value::Null))
                .map_err(|e| {
                    DraftError::Refuse(format!(
                        "The structured outcome does not meet the scope's contract: {e}"
                    ))
                })?;
            contract_check = Some(ContractCheck {
                contract_ref,
                result: ContractResult::Met,
                checked_by: ActorRef::Harness,
            });
        }
        let summary: Vec<_> = narrative
            .map(ToOwned::to_owned)
            .into_iter()
            .chain(structured.map(Value::to_string))
            .collect();
        let projection_id = s.next_id();
        let projection = Projection {
            id: projection_id,
            rung: Rung::RESULT,
            content_ref: if summary.is_empty() {
                None
            } else {
                Some(s.put_json(&Item::text(Role::User, summary.join("\n")))?)
            },
            selected_entries: Vec::new(),
            stated_facts: Vec::new(),
            elided: Elided::default(),
            authored_by: author.clone(),
            first_hand: true,
            defined_by: at,
        };
        let outcome = Outcome {
            id: s.next_id(),
            attempt_id,
            narrative_ref: narrative.map(|v| s.put_json(&v)).transpose()?,
            structured_ref: structured.map(|v| s.put_json(v)).transpose()?,
            projections: vec![projection],
            exports: Vec::new(),
            notes: Vec::new(),
            source_refs: vec![SourceRef::Invocation {
                invocation_id: self.invocation,
            }],
            signal_id: None,
            contract_check,
            template_ref: None,
            defined_by: at,
        };
        let disposition = ClosureDisposition::Completed;
        let rules = StoreMaterializer::new(s.store())
            .with_state(s.state())
            .cut_rules()
            .with_outcome(&outcome, disposition);
        let transition = finish(
            s.state(),
            Finish {
                expected_head: s.state().head_revision_id,
                revision_id: s.next_id(),
                disposition,
                reason_ref: None,
                outcome: outcome.clone(),
                projection_id,
                result_entry_id: s.next_id(),
                operations: Vec::new(),
                decision,
                trigger: None,
                defined_by: at,
            },
            &rules,
            &s.env().ids.as_ref(),
        )?;
        Ok((
            transition,
            ToolResult::text("Scope finished.").with_structured(json!({"outcome":outcome.id})),
        ))
    }
}

fn separate_decision(
    session: &Session,
    mut proposal: Proposal,
    mut verdict: Verdict,
) -> Vec<EventDraft> {
    proposal.defined_by = session.event_ref(session.next_id());
    verdict.defined_by = session.event_ref(session.next_id());
    vec![
        EventDraft::new(
            proposal.defined_by.event_id,
            proposal.proposed_by.clone(),
            Payload::ProposalRecorded(proposal),
        ),
        EventDraft::new(
            verdict.defined_by.event_id,
            verdict.decided_by.clone(),
            Payload::VerdictRecorded(verdict),
        ),
    ]
}
