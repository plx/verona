//! Harness-initiated repair scopes after a configured check fails (#117).
//!
//! The command is frozen into the repair scope's contract. The shell operation
//! runs under the same rules and interruption handling as a model-requested
//! shell call. Its settlement and any scope transition are one journal commit.

use crate::controls::{SettingsError, read_object};
use crate::r#loop::LoopError;
use crate::prepare::{FrozenModelConfig, PrepareInput, RequestCosts, build_request};
use crate::scope_tools::{artifacts, materialize::StoreMaterializer, separate_decision};
use crate::session::{EventDraft, Session};
use serde_json::{Value, json};
use verona_content::block::{ContentBlock, ToolCallBlock};
use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::control::ApprovalMode;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, ObjectRef, OperationId, PolicyId};
use verona_model::outcome::{ContractCheck, ContractResult, Elided, Outcome, Projection, Rung};
use verona_model::policy::{PolicySet, TransitionCost};
use verona_model::pressure::TokenCosts;
use verona_model::proposal::{
    Decision, InformedBy, Proposal, ProposalKind, ProposalSurface, Verdict,
};
use verona_model::refs::{ActorRef, EntryRef, EventRef, SourceRef};
use verona_model::revision::{Trigger, TriggerKind};
use verona_model::scope::{ClosureDisposition, Declaration, Scope, ScopeDraft};
use verona_model::state::SessionState;
use verona_model::transition::{
    Append, ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, append, enter, finish,
};
use verona_tokens::heuristic::HeuristicEstimator;
use verona_tools::result::ToolResult;

pub(crate) fn changed_file(call: &ToolCallBlock, result: &ToolResult) -> bool {
    if call.name == "apply_patch"
        && let Some(files) = result
            .structured
            .as_ref()
            .and_then(|v| v["files"].as_array())
    {
        // A later hunk can fail after earlier mutations have committed.
        return !files.is_empty();
    }
    !result.is_error
        && matches!(
            call.name.as_str(),
            "write" | "edit" | "multi_edit" | "apply_patch"
        )
        && result
            .structured
            .as_ref()
            .and_then(|v| v["changed"].as_bool())
            != Some(false)
}

/// Read the optional after-edit command from configuration values.
///
/// # Errors
///
/// Returns an error if the configured command is not a nonempty string.
pub fn command(values: &toml::Table) -> Result<Option<&str>, SettingsError> {
    values
        .get("checks")
        .and_then(|section| section.get("after_edit"))
        .map(|value| {
            value
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or(SettingsError::InvalidCheck)
        })
        .transpose()
}

pub(crate) fn policy_id() -> PolicyId {
    versioned("scope.after_edit_check")
}

fn versioned(name: &str) -> PolicyId {
    PolicyId::new(name, 1).expect("valid built-in policy name")
}

fn policies(state: &SessionState) -> PolicySet {
    let mut set = state.policies.clone().unwrap_or_else(|| PolicySet {
        scope_regime: policy_id(),
        approval: versioned("scope.approval"),
        signal_resolution: versioned("scope.nearest_receiver"),
        projection: versioned("scope.check_headline"),
        relief: versioned("relief.default"),
        capability: versioned("capability.default"),
    });
    set.scope_regime = policy_id();
    set.projection = versioned("scope.check_headline");
    set
}

// The template distinguishes this host policy from arbitrary harness goals,
// whose contracts can be other object formats.
const CHECK_TEMPLATE: &[u8] = br#"{"template":"verona.after_edit_check","version":1}"#;

pub(crate) struct FrozenCheck {
    reference: ObjectRef,
    command: String,
    checkout: bool,
}

pub(crate) fn contract(s: &Session, scope: &Scope) -> Result<Option<FrozenCheck>, SettingsError> {
    let Some(reference) = scope.outcome_contract_ref().filter(|_| {
        scope.goal_authority() == &ActorRef::Harness
            && scope.template_ref() == Some(ObjectRef::of(CHECK_TEMPLATE))
    }) else {
        return Ok(None);
    };
    let value: Value = read_object(s, reference)?;
    Ok(value
        .get("verona_after_edit_check")
        .and_then(Value::as_str)
        .map(|cmd| FrozenCheck {
            reference,
            command: cmd.to_owned(),
            // Contracts created before checkout trust came from host settings.
            checkout: value
                .get("checkout")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }))
}

/// Process status used for policy transitions, captured before text and
/// structured output are redacted for persistence.
#[derive(Clone, Copy)]
pub(crate) enum CheckStatus {
    Unknown,
    Known { exit: Option<i64> },
}

impl CheckStatus {
    pub(crate) fn from_result(result: &ToolResult, known: bool) -> Self {
        if !known {
            return Self::Unknown;
        }
        let exit = result
            .structured
            .as_ref()
            .filter(|v| v["outcome"] == "completed")
            .and_then(|v| v["exit_code"].as_i64());
        Self::Known { exit }
    }
}

pub(crate) struct Check {
    pub(crate) command: String,
    checkout: bool,
    active: Option<(AttemptId, ObjectRef)>,
}

impl Check {
    pub(crate) fn after_round(
        s: &Session,
        edited: bool,
        previous: Option<AttemptId>,
    ) -> Result<Option<Self>, LoopError> {
        let state = s.state();
        let stack = state.context.stack()?;
        let top = stack.top().map(|f| f.attempt_id);
        if !edited && previous == top {
            return Ok(None);
        }
        let settings = s.settings()?;
        for frame in stack.frames().iter().rev() {
            let attempt = state.attempts.get(frame.attempt_id).expect("stack attempt");
            let scope = state.scopes.get(attempt.scope_id).expect("stack scope");
            if let Some(frozen) = contract(s, scope)? {
                // A checkout cannot retain authority through a repair scope
                // after revocation. The host can independently permit exactly
                // this command in its current after-edit settings.
                if frozen.checkout
                    && !settings.workspace_trusted
                    && command(&settings.ambient)? != Some(frozen.command.as_str())
                {
                    return Ok(None);
                }
                // The check belongs to this attempt. When a child returns, the
                // completed child edits are checked at the parent's boundary.
                return Ok((Some(frame.attempt_id) == top).then_some(Self {
                    command: frozen.command,
                    checkout: frozen.checkout,
                    active: Some((frame.attempt_id, frozen.reference)),
                }));
            }
        }
        if !edited {
            return Ok(None);
        }
        Ok(command(&settings.ambient)?.map(|cmd| Self {
            command: cmd.into(),
            checkout: settings.check_authority == crate::controls::CheckAuthority::Checkout,
            active: None,
        }))
    }

    pub(crate) fn after_result(
        &self,
        s: &Session,
        state: &SessionState,
        operation: OperationId,
        settled: EventRef,
        result: &ToolResult,
        status: CheckStatus,
    ) -> Result<Vec<EventDraft>, LoopError> {
        let set = policies(state);
        let mut events = Vec::new();
        if state.policies.as_ref() != Some(&set) {
            events.push(EventDraft::new(
                s.next_id(),
                ActorRef::Harness,
                Payload::PolicySelected(set),
            ));
        }
        let CheckStatus::Known { exit } = status else {
            return Ok(events);
        };
        let at = s.event_ref(s.next_id());
        let check = Evidence {
            s,
            state,
            operation,
            settled,
            at,
        };
        let text = format!("Check `{}`: {}", self.command, result.joined_text());
        let mode = state.controls.approval.lifecycle_proposal;
        let mut tx = match (self.active, exit) {
            (None, Some(0)) => return Ok(events),
            (_, None) => check.notice(&format!("Check did not produce an exit code. {text}"))?,
            (None, Some(_)) => check.open(&self.command, self.checkout, &text)?,
            (Some((attempt, contract)), Some(0))
                if state
                    .operations
                    .outstanding_anchored_to(attempt)
                    .next()
                    .is_none() =>
            {
                check.close(attempt, contract, &self.command, &text)?
            }
            (_, _) => check.notice(&text)?,
        };
        if mode != ApprovalMode::AcceptAll
            && let Some(LifecycleDecision::Embedded {
                proposal,
                mut verdict,
            }) = tx.decision.take()
        {
            if mode == ApprovalMode::Auto {
                // The model reviewer is not available in the current engine.
                // Record the escalated decision and keep the existing stack.
                let reason =
                    "The check needs a lifecycle review before the repair scope can change.";
                verdict.decision = Decision::Escalate;
                verdict.reason_ref = Some(s.put_json(&reason)?);
                tx = check.notice(&format!("{reason} {text}"))?;
            } else {
                tx.decision = Some(LifecycleDecision::Recorded {
                    proposal_id: proposal.id,
                });
            }
            events.extend(separate_decision(s, *proposal, *verdict));
        }
        events.push(EventDraft::new(
            at.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(tx)),
        ));
        Ok(events)
    }
}

struct Evidence<'a> {
    s: &'a Session,
    state: &'a SessionState,
    operation: OperationId,
    settled: EventRef,
    at: EventRef,
}

impl Evidence<'_> {
    fn source(&self) -> SourceRef {
        SourceRef::Operation {
            operation_id: self.operation,
        }
    }

    fn decision(
        &self,
        kind: ProposalKind,
        target: Option<AttemptId>,
        body: ObjectRef,
    ) -> LifecycleDecision {
        let id = self.s.next_id();
        LifecycleDecision::Embedded {
            proposal: Box::new(Proposal {
                id,
                kind,
                proposed_by: ActorRef::Harness,
                surface: ProposalSurface::Host,
                attempt_id: target,
                body_ref: body,
                informed_by: (kind == ProposalKind::Finish).then(|| InformedBy {
                    pressure: self.state.pressure_event,
                    outstanding_operations: target
                        .into_iter()
                        .flat_map(|attempt| self.state.operations.outstanding_anchored_to(attempt))
                        .map(|op| op.id)
                        .collect(),
                }),
                defined_by: self.at,
            }),
            verdict: Box::new(Verdict {
                proposal_id: id,
                mode: self.state.controls.approval.lifecycle_proposal,
                decided_by: ActorRef::Harness,
                policy_id: policy_id(),
                decision: Decision::Accept,
                reason_ref: None,
                defined_by: self.at,
            }),
        }
    }

    fn trigger(&self, kind: &str) -> Trigger {
        Trigger {
            kind: TriggerKind::Other(kind.into()),
            evidence: vec![self.settled],
        }
    }

    fn entry(&self, text: &str, attempt: Option<AttemptId>) -> Result<NewEntry, LoopError> {
        Ok(NewEntry::new(
            self.s.next_id(),
            EntryBody::Content {
                content_ref: self.s.put_json(&Item::text(Role::User, text))?,
                source_refs: vec![self.source()],
                origin_attempt_id: attempt,
                protocol_group_id: None,
            },
        ))
    }

    fn notice(&self, text: &str) -> Result<ContextTransition, LoopError> {
        let top = self.state.context.stack()?.top().map(|f| f.attempt_id);
        Ok(append(
            self.state,
            Append {
                expected_head: self.state.head_revision_id,
                revision_id: self.s.next_id(),
                added: vec![self.entry(text, top)?],
                defined_by: self.at,
            },
        )?)
    }

    fn open(
        &self,
        command: &str,
        checkout: bool,
        text: &str,
    ) -> Result<ContextTransition, LoopError> {
        let s = self.s;
        let goal = format!(
            "Repair the failed check. The scope closes when `{command}` exits successfully.\n{text}"
        );
        let goal_ref = s.put_json(&goal)?;
        let scope = Scope::new(ScopeDraft {
            id: s.next_id(),
            goal_ref,
            goal_brief_ref: Some(s.put_json(&format!("Repair the failed check: {command}"))?),
            outcome_contract_ref: Some(
                s.put_json(&json!({"verona_after_edit_check": command, "checkout": checkout}))?,
            ),
            signal_hints: vec![],
            goal_authority: ActorRef::Harness,
            declared: Declaration::Upfront,
            revises: None,
            template_ref: Some(s.put(&verona_store::objects::MediaType::JSON, CHECK_TEMPLATE)?),
            defined_by: self.at,
        });
        let attempt = s.next_id();
        let target = self.state.context.stack()?.top().map(|f| f.attempt_id);
        let mut tx = enter(
            self.state,
            Enter {
                expected_head: self.state.head_revision_id,
                revision_id: s.next_id(),
                scope,
                attempt_id: attempt,
                marker_id: s.next_id(),
                initial: vec![self.entry(&goal, Some(attempt))?],
                decision: self.decision(ProposalKind::Enter, target, goal_ref),
                trigger: Some(self.trigger("check_failed")),
                defined_by: self.at,
            },
        )?;
        tx.cost = Some(TransitionCost::default());
        Ok(tx)
    }

    fn projection(&self, rung: Rung, text: &str) -> Result<Projection, LoopError> {
        Ok(Projection {
            id: self.s.next_id(),
            rung,
            content_ref: Some(self.s.put_json(&Item::text(Role::User, text))?),
            selected_entries: vec![],
            stated_facts: vec![],
            elided: Elided::default(),
            authored_by: ActorRef::Harness,
            first_hand: true,
            defined_by: self.at,
        })
    }

    fn close(
        &self,
        attempt_id: AttemptId,
        contract_ref: ObjectRef,
        command: &str,
        text: &str,
    ) -> Result<ContextTransition, LoopError> {
        let s = self.s;
        let headline = self.projection(
            Rung::HEADLINE,
            &format!(
                "Check passed: {}",
                command.lines().collect::<Vec<_>>().join(" ")
            ),
        )?;
        let projection_id = headline.id;
        let structured =
            s.put_json(&json!({"command":command,"exit_code":0,"operation":self.operation}))?;
        let (notes, exports) = artifacts(s, attempt_id)?;
        let outcome = Outcome {
            id: s.next_id(),
            attempt_id,
            narrative_ref: Some(s.put_json(&text)?),
            structured_ref: Some(structured),
            projections: vec![self.projection(Rung::RESULT, text)?, headline],
            notes,
            exports,
            source_refs: vec![self.source()],
            signal_id: None,
            contract_check: Some(ContractCheck {
                contract_ref,
                result: ContractResult::Met,
                checked_by: ActorRef::Harness,
            }),
            template_ref: None,
            defined_by: self.at,
        };
        let rules = StoreMaterializer::for_invocation(
            s.store(),
            self.state,
            self.state
                .operations
                .get(self.operation)
                .and_then(|op| op.origin_invocation_id),
        )
        .cut_rules()
        .with_outcome(&outcome, ClosureDisposition::Completed);
        let mut tx = finish(
            self.state,
            Finish {
                expected_head: self.state.head_revision_id,
                revision_id: s.next_id(),
                disposition: ClosureDisposition::Completed,
                reason_ref: None,
                outcome: outcome.clone(),
                projection_id,
                result_entry_id: s.next_id(),
                operations: vec![],
                decision: self.decision(ProposalKind::Finish, Some(attempt_id), structured),
                trigger: Some(self.trigger("check_passed")),
                defined_by: self.at,
            },
            &rules,
            &s.env().ids.as_ref(),
        )?;
        tx.cost = Some(self.cost(&tx)?);
        Ok(tx)
    }

    fn cost(&self, tx: &ContextTransition) -> Result<TransitionCost, LoopError> {
        let s = self.s;
        let mut cost = TransitionCost::default();
        let live = self
            .state
            .context
            .head()
            .expect("closing scope has a live path");
        let prefix = live
            .prefix_through(tx.revision.basis)
            .expect("validated cut");
        for entry in live.after(&prefix).expect("prefix of live path") {
            if let EntryBody::Content { content_ref, .. } = entry.body
                && !entry.base.is_copy()
            {
                let item: Item = read_object(s, content_ref)?;
                if item.content.iter().any(ContentBlock::is_provider_bound) {
                    cost.bound_content_dropped.push(EntryRef {
                        session_id: s.id(),
                        entry_id: entry.id(),
                    });
                }
            }
        }
        let latest = self
            .state
            .invocations
            .records()
            .filter(|record| record.model_received() && record.input.epoch_id == live.epoch_id())
            .max_by_key(|record| record.input.observed_through_seq);
        let Some(input) = latest.map(|record| &record.input) else {
            return Ok(cost);
        };
        let context = &self.state.context;
        let original = context
            .revision(input.context_revision_id)
            .and_then(|revision| context.tree()?.path_to(revision.head))
            .ok_or(LoopError::EmptyContext)?;
        let marks = input.cache_marks.as_deref().unwrap_or_default();
        // When the last recorded breakpoint disappears, retained entries
        // after the previous surviving mark are sent at uncached cost.
        if marks.iter().any(|mark| !prefix.contains(mark.entry_id)) {
            let saved = marks
                .iter()
                .rev()
                .find(|mark| prefix.contains(mark.entry_id))
                .map(|mark| mark.entry_id);
            let retained_mark = prefix.prefix_through(saved).expect("surviving mark");
            let frozen: FrozenModelConfig = read_object(s, input.model_config_ref)?;
            let preamble = read_object(s, input.preamble_ref)?;
            let built = build_request(
                &PrepareInput {
                    session_id: s.id(),
                    invocation_id: input.invocation_id,
                    context_revision_id: input.context_revision_id,
                    observed_through_seq: input.observed_through_seq,
                    control_revision_ref: &input.control_revision_ref,
                    epoch: s.epoch().ok_or(LoopError::NoEpoch)?,
                    preamble: &preamble,
                    path: &original,
                    config: &frozen.config,
                },
                &StoreMaterializer::new(s.store())
                    .with_state(self.state)
                    .with_adapter(&input.adapter_id),
            )?;
            let costs = RequestCosts::count(&built.request, &HeuristicEstimator::default());
            cost.tokens_billed_again = prefix
                .after(&retained_mark)
                .expect("surviving prefix")
                .into_iter()
                .map(|e| costs.entry_tokens(e))
                .fold(0, u64::saturating_add);
        }
        for entry in &tx.entries {
            if entry
                .base
                .derived_from
                .iter()
                .any(|source| original.contains(source.entry_id))
                && let EntryBody::Content { content_ref, .. } = entry.body
            {
                let mut item: Item = read_object(s, content_ref)?;
                item.content.retain(|block| !block.is_provider_bound());
                cost.tokens_billed_again =
                    cost.tokens_billed_again
                        .saturating_add(RequestCosts::item_tokens(
                            &item,
                            &HeuristicEstimator::default(),
                        ));
            }
        }
        Ok(cost)
    }
}
