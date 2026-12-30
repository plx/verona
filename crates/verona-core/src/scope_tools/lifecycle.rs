//! Turns a permission-checked tool call into a scope proposal (#113, #657, #1596).

use serde_json::{Value, json};
use verona_content::block::{ContentBlock, ToolCallBlock, ToolResultBlock};
use verona_content::item::Item;
use verona_model::apply::Payload;
use verona_model::control::ApprovalMode;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, InvocationId, OperationId, ProtocolGroupId};
use verona_model::outcome::{ContractCheck, ContractResult};
use verona_model::proposal::{
    Decision, InformedBy, Proposal, ProposalKind, ProposalSurface, Verdict,
};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::scope::{ClosureDisposition, Declaration, Scope, ScopeDraft};
use verona_model::transition::{
    ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, Succeed, TransitionError, enter,
    finish, succeed,
};
use verona_permissions::approval::{
    ApprovalDecision, ApprovalOutcome, ApprovalRequest, ApprovalSource,
};
use verona_permissions::matcher::Reason;
use verona_skills::scope::{ScopedSkill, extend_schema};
use verona_tools::result::ToolResult;
use verona_tools::tool::Tool;
use verona_tools::validate::{CompiledSchema, SchemaBoundary, SchemaCache};

use super::{Command, materialize::StoreMaterializer};
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::session::{EventDraft, Session};

pub(crate) struct ScopeCall<'a> {
    pub(crate) command: Command,
    pub(crate) skill: Option<ScopedSkill>,
    pub(crate) call: &'a ToolCallBlock,
    pub(crate) invocation: InvocationId,
    pub(crate) operation: OperationId,
    pub(crate) group: Option<ProtocolGroupId>,
    /// Whether the model is told how to read a full goal.
    pub(crate) goals_readable: bool,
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
    Engine(Box<LoopError>),
}

impl From<LoopError> for DraftError {
    fn from(e: LoopError) -> Self {
        Self::Engine(Box::new(e))
    }
}

impl From<crate::session::SessionError> for DraftError {
    fn from(e: crate::session::SessionError) -> Self {
        Self::Engine(Box::new(e.into()))
    }
}

impl From<crate::controls::SettingsError> for DraftError {
    fn from(e: crate::controls::SettingsError) -> Self {
        Self::Engine(Box::new(e.into()))
    }
}

impl From<TransitionError> for DraftError {
    fn from(e: TransitionError) -> Self {
        Self::Refuse(e.to_string())
    }
}

/// A typed command retains its own contract identity through replay.
/// Validate at the original native boundary so a refusal names the field
/// and a correction, without echoing the model's rejected values.
fn check_structured(
    session: &Session,
    scope: &Scope,
    schema: &Value,
    structured: Option<&Value>,
) -> Result<(), DraftError> {
    fn invalid(error: impl std::fmt::Display) -> DraftError {
        DraftError::Refuse(format!("Invalid recorded outcome contract: {error}"))
    }
    fn mismatch(error: impl std::fmt::Display) -> DraftError {
        DraftError::Refuse(format!(
            "The structured outcome does not meet the scope's contract: {error}"
        ))
    }
    let result = || {
        structured.ok_or_else(|| {
            DraftError::Refuse("The scope's contract requires a structured outcome.".into())
        })
    };
    if let Some(binding) = crate::commands::typed_outcome(session, scope)? {
        let contract = SchemaCache::new()
            .native(
                &binding.label,
                binding.revision,
                SchemaBoundary::Outcome,
                &serde_json::to_vec(schema).map_err(invalid)?,
            )
            .map_err(invalid)?;
        contract.validate(result()?).map_err(mismatch)
    } else {
        let contract = CompiledSchema::compile(schema).map_err(invalid)?;
        contract.validate(result()?).map_err(mismatch)
    }
}

/// A proposed change with the verdict on it so far.
struct Draft {
    proposal: Proposal,
    verdict: Verdict,
    /// The innermost open attempt.
    top: Option<AttemptId>,
}

// Freeze the estimate and verdict before committing the accepted cut (#654).
fn accepted(
    session: &Session,
    at: EventRef,
    mode: ApprovalMode,
    mut transition: ContextTransition,
    result: ToolResult,
) -> Result<ScopeAction, LoopError> {
    super::cost::record(session, session.state(), &mut transition)?;
    let mut events = Vec::new();
    if mode == ApprovalMode::Manual {
        #[expect(
            clippy::unreachable,
            reason = "`ScopeCall::decide`, the only caller, builds the transition with an embedded decision"
        )]
        let Some(LifecycleDecision::Embedded { proposal, verdict }) = transition.decision.take()
        else {
            unreachable!("the validated scope command has an embedded decision");
        };
        transition.decision = Some(LifecycleDecision::Recorded {
            proposal_id: proposal.id,
        });
        events = separate_decision(session, *proposal, *verdict);
    }
    events.push(EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(transition)),
    ));
    Ok(ScopeAction {
        result,
        events,
        replaces_result: true,
    })
}

impl ScopeCall<'_> {
    pub(crate) fn propose(
        &self,
        session: &Session,
        answer: Option<&ApprovalOutcome>,
        standing: Option<verona_model::id::ObjectRef>,
        refusal: Option<&str>,
        informed_by: Option<InformedBy>,
    ) -> Result<ScopeAction, LoopError> {
        let refusal = refusal.map(|reason| DraftError::Refuse(reason.to_owned()));
        if !self.command.changes_context(&self.call.arguments) {
            return match refusal.map_or_else(|| self.record_or_offer(session), Err) {
                Ok(action) => Ok(action),
                Err(DraftError::Refuse(reason)) => Ok(ScopeAction {
                    result: ToolResult::error(reason),
                    events: Vec::new(),
                    replaces_result: false,
                }),
                Err(DraftError::Engine(e)) => Err(*e),
            };
        }
        let mut draft = self.draft(session, informed_by)?;
        let decided =
            refusal.map_or_else(|| self.decide(session, &mut draft, answer, standing), Err);
        let reason = match decided {
            Ok(action) => return Ok(action),
            Err(DraftError::Refuse(reason)) => reason,
            Err(DraftError::Engine(e)) => return Err(*e),
        };
        let Draft {
            proposal,
            mut verdict,
            ..
        } = draft;
        verdict.decision = Decision::Reject;
        verdict.reason_ref = Some(session.put_json(&reason)?);
        Ok(ScopeAction {
            result: ToolResult::error(&reason),
            events: separate_decision(session, proposal, verdict),
            replaces_result: false,
        })
    }

    /// Why the call is refused even if a person allows it, or `None` when it
    /// would then be carried out (#1453).
    ///
    /// Ask this before a person. It takes the same path as [`Self::propose`]
    /// with a person's yes and commits nothing, so the two agree on every
    /// check and its text. The session can change until the answer comes, so
    /// `propose` checks all of it again.
    pub(crate) fn refused(&self, session: &Session) -> Result<Option<String>, LoopError> {
        let outcome = if self.command.changes_context(&self.call.arguments) {
            let allowed = ApprovalOutcome {
                id: self.operation.scope_change_approval(),
                decision: ApprovalDecision::AllowOnce,
                source: ApprovalSource::Approver,
                remembered: None,
            };
            let mut draft = self.draft(session, None)?;
            self.decide(session, &mut draft, Some(&allowed), None)
        } else {
            self.record_or_offer(session)
        };
        match outcome {
            Ok(_) => Ok(None),
            Err(DraftError::Refuse(reason)) => Ok(Some(reason)),
            Err(DraftError::Engine(e)) => Err(*e),
        }
    }

    fn draft(
        &self,
        session: &Session,
        informed_by: Option<InformedBy>,
    ) -> Result<Draft, LoopError> {
        let at = session.event_ref(session.next_id());
        let author = ActorRef::Model {
            invocation_id: Some(self.invocation),
        };
        let top = session.state().context.stack()?.top().map(|f| f.attempt_id);
        let kind = match self.command {
            Command::Enter => ProposalKind::Enter,
            Command::Succeed => ProposalKind::Succeed,
            Command::Finish => ProposalKind::Finish,
            Command::Retry => ProposalKind::Retry,
            Command::Rewind => ProposalKind::Rewind,
            Command::Fold => ProposalKind::Fold,
            Command::Raise => ProposalKind::Raise,
            #[expect(
                clippy::unreachable,
                reason = "no note or export passes `Command::changes_context`, which the callers check first"
            )]
            Command::Note | Command::Export => unreachable!("records are handled directly"),
        };
        let proposal = Proposal {
            id: session.next_id(),
            kind,
            proposed_by: author,
            surface: ProposalSurface::ToolCall,
            attempt_id: if self.command == Command::Retry {
                self.retry_target(session, top).ok()
            } else {
                top
            },
            body_ref: session.put_json(&self.call.arguments)?,
            informed_by,
            defined_by: at,
        };
        let mode = if self.command == Command::Raise {
            session.state().controls.approval.signal_resolution
        } else {
            session.state().controls.approval.lifecycle_proposal
        };
        let policy_id = crate::controls::session_policies(session.state())
            .approval
            .clone();
        let verdict = Verdict {
            proposal_id: proposal.id,
            mode,
            decided_by: ActorRef::Harness,
            policy_id,
            decision: Decision::Accept,
            reason_ref: None,
            defined_by: at,
        };
        Ok(Draft {
            proposal,
            verdict,
            top,
        })
    }

    /// Reviews the draft and builds what carries it out. The verdict says who
    /// decided, also when the change is refused.
    fn decide(
        &self,
        session: &Session,
        draft: &mut Draft,
        answer: Option<&ApprovalOutcome>,
        standing: Option<verona_model::id::ObjectRef>,
    ) -> Result<ScopeAction, DraftError> {
        if let Some(reason) = self.review(answer, standing, &mut draft.verdict) {
            return Err(DraftError::Refuse(reason));
        }
        let Draft {
            proposal,
            verdict,
            top,
        } = &*draft;
        let author = &proposal.proposed_by;
        if self.command == Command::Raise {
            return self.raise(session, author, &verdict.decided_by, *top);
        }
        let at = proposal.defined_by;
        let decision = LifecycleDecision::Embedded {
            proposal: Box::new(proposal.clone()),
            verdict: Box::new(verdict.clone()),
        };
        let (transition, result) = self.build(session, at, author, *top, decision)?;
        Ok(accepted(session, at, verdict.mode, transition, result)?)
    }

    pub(crate) fn approval_request(&self, s: &Session) -> Option<ApprovalRequest> {
        if !self.command.changes_context(&self.call.arguments) {
            return None;
        }
        ((if self.command == Command::Raise {
            s.state().controls.approval.signal_resolution
        } else {
            s.state().controls.approval.lifecycle_proposal
        }) == ApprovalMode::Manual)
            .then(|| ApprovalRequest {
                id: self.operation.scope_change_approval(),
                tool: self.call.name.to_string(),
                summary: self.call.arguments.to_string(),
                reason: Reason::NotReadOnly,
                explanation: "The session requires manual approval for scope proposals.".into(),
                suggested_rule: None,
            })
    }

    fn review(
        &self,
        answer: Option<&ApprovalOutcome>,
        standing: Option<verona_model::id::ObjectRef>,
        verdict: &mut Verdict,
    ) -> Option<String> {
        let mut schema = self.command.input_schema();
        if self.skill.is_some() {
            extend_schema(&mut schema);
        }
        #[expect(
            clippy::expect_used,
            reason = "the built-in scope tool schemas are fixed and valid"
        )]
        let checked =
            CompiledSchema::compile(&schema).expect("built-in scope tool schema is valid");
        if let Err(error) = checked.validate(&self.call.arguments) {
            return Some(error.to_string());
        }
        match verdict.mode {
            ApprovalMode::AcceptAll => None,
            ApprovalMode::Auto => {
                Some("This session requires a reviewing model for lifecycle proposals.".into())
            }
            ApprovalMode::Manual => {
                if let Some(permission) = standing {
                    verdict.decided_by = ActorRef::User;
                    verdict.reason_ref = Some(permission);
                    return None;
                }
                let Some(answer) = answer else {
                    return Some("Manual scope approval needs a user decision.".into());
                };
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
            Command::Enter => self.open(s, at, author, None, decision),
            Command::Succeed => {
                let id = top.ok_or_else(|| {
                    DraftError::Refuse("There is no open scope to revise.".into())
                })?;
                let state = s.state();
                #[expect(
                    clippy::expect_used,
                    reason = "the reducer puts only recorded attempts on the stack"
                )]
                let attempt = state.attempts.get(id).expect("open attempt");
                let prior = state
                    .scopes
                    .get(attempt.scope_id)
                    .ok_or(TransitionError::UnknownScope(attempt.scope_id))?;
                if !matches!(prior.goal_authority(), ActorRef::Model { .. }) {
                    return Err(DraftError::Refuse(
                        "Only a model-created goal can be revised with scope_succeed.".into(),
                    ));
                }
                self.open(s, at, author, Some(prior), decision)
            }
            #[expect(
                clippy::unreachable,
                reason = "no note or export passes `Command::changes_context`, which the callers check first"
            )]
            Command::Note | Command::Export => unreachable!("records are handled directly"),
            #[expect(
                clippy::unreachable,
                reason = "`decide` hands a raise to `ScopeCall::raise` before it calls this"
            )]
            Command::Raise => unreachable!("raises use a signal resolution"),
            Command::Retry => self.retry(s, at, top, decision),
            Command::Rewind | Command::Fold => self.cut(s, at, author, decision),
            Command::Finish => self.finish(
                s,
                at,
                top.ok_or_else(|| DraftError::Refuse("There is no open scope to finish.".into()))?,
                decision,
            ),
        }
    }

    fn open(
        &self,
        s: &Session,
        at: EventRef,
        author: &ActorRef,
        previous: Option<&Scope>,
        decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let args = &self.call.arguments;
        let goal = args["goal"]
            .as_str()
            .ok_or_else(|| DraftError::Refuse("Supply the goal as a string.".into()))?;
        let brief = args.get("brief").and_then(Value::as_str);
        if let Some(schema) = args.get("outcome_contract") {
            CompiledSchema::compile(schema)
                .map_err(|e| DraftError::Refuse(format!("Invalid outcome contract: {e}")))?;
        }
        let attempt_id = s.next_id();
        let draft = ScopeDraft {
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
        };
        if let Some(prior) = previous
            && prior.goal_ref() == draft.goal_ref
            && prior.outcome_contract_ref() == draft.outcome_contract_ref
        {
            return Err(DraftError::Refuse(
                "The goal and success criteria are unchanged. Continue working or use scope_retry for a new attempt.".into(),
            ));
        }
        let (acknowledgment, result) = self.opening_answer(s, attempt_id, brief.unwrap_or(goal))?;
        if let Some(prior) = previous {
            let transition = succeed(
                s.state(),
                Succeed {
                    expected_head: s.state().head_revision_id,
                    revision_id: s.next_id(),
                    successor: prior.successor(draft),
                    attempt_id,
                    marker_id: s.next_id(),
                    revised_goal: acknowledgment,
                    reason_ref: None,
                    operations: Vec::new(),
                    decision,
                    trigger: None,
                    defined_by: at,
                },
            )?;
            return Ok((transition, result));
        }

        let mut initial = vec![acknowledgment];
        initial.extend(self.skill.as_ref().map(ScopedSkill::entry));
        let transition = enter(
            s.state(),
            Enter {
                expected_head: s.state().head_revision_id,
                revision_id: s.next_id(),
                scope: Scope::new(draft),
                attempt_id,
                marker_id: s.next_id(),
                initial,
                decision,
                trigger: None,
                defined_by: at,
            },
        )?;
        Ok((transition, result))
    }

    fn opening_answer(
        &self,
        s: &Session,
        attempt_id: AttemptId,
        shown: &str,
    ) -> Result<(NewEntry, ToolResult), DraftError> {
        let handle = format!("a{}", s.state().context.revisions().count() + 1);
        let revision = if self.command == Command::Succeed {
            "Revised the goal. "
        } else {
            ""
        };
        let loaded = self.skill.as_ref().map_or_else(String::new, |skill| {
            format!(" Loaded skill {} for this attempt.", skill.skill.name)
        });
        let result = ToolResult::text(format!("{revision}Opened {handle}. {shown}{loaded}"));
        let ack = Item::user(vec![
            ToolResultBlock::new(
                self.call.id.clone(),
                vec![ContentBlock::text(result.joined_text())],
            )
            .into(),
        ]);
        let acknowledgment = NewEntry::new(
            s.next_id(),
            EntryBody::Content {
                content_ref: s.put_json(&ack)?,
                source_refs: vec![SourceRef::Operation {
                    operation_id: self.operation,
                }],
                origin_attempt_id: Some(attempt_id),
                protocol_group_id: self.group,
            },
        );
        Ok((acknowledgment, result))
    }

    fn finish(
        &self,
        s: &Session,
        at: EventRef,
        attempt_id: AttemptId,
        decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let args = &self.call.arguments;
        #[expect(
            clippy::expect_used,
            reason = "the reducer puts only recorded attempts on the stack"
        )]
        let attempt = s
            .state()
            .attempts
            .get(attempt_id)
            .expect("open attempt is recorded");
        let scope = s
            .state()
            .scopes
            .get(attempt.scope_id)
            .ok_or(TransitionError::UnknownScope(attempt.scope_id))?;
        if crate::checks::contract(s, scope)?.is_some() {
            return Err(DraftError::Refuse(
                "This repair scope closes when its recorded check passes after an edit.".into(),
            ));
        }
        let structured = args.get("structured");
        let narrative = args.get("narrative").and_then(Value::as_str);
        let mut contract_check = None;
        if let Some(contract_ref) = scope.outcome_contract_ref() {
            let schema: Value = read_object(s, contract_ref)?;
            check_structured(s, scope, &schema, structured)?;
            contract_check = Some(ContractCheck {
                contract_ref,
                result: ContractResult::Met,
                checked_by: ActorRef::Harness,
            });
        }
        let (mut outcome, projection_id) =
            self.outcome(s, attempt_id, at, narrative, structured)?;
        outcome.contract_check = contract_check;
        let disposition = ClosureDisposition::Completed;
        let rules = StoreMaterializer::for_invocation(s.store(), s.state(), Some(self.invocation))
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

pub(crate) fn separate_decision(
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
