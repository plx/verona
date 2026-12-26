//! Harness-initiated repair scopes after a configured check fails (#117).
//!
//! The command is frozen into the repair scope's contract. The shell operation
//! runs under the same rules and interruption handling as a model-requested
//! shell call. Its settlement and any scope transition are one journal commit.

use crate::controls::{SettingsError, read_object};
use crate::r#loop::LoopError;
use crate::scope_tools::{artifacts, materialize::StoreMaterializer, separate_decision};
use crate::session::{EventDraft, Session};
use serde_json::{Value, json};
use verona_config::load::{Config, ConfigError};
use verona_config::schema::CHECKS;
use verona_content::block::ToolCallBlock;
use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::control::ApprovalMode;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, ObjectRef, OperationId, PolicyId};
use verona_model::outcome::{ContractCheck, ContractResult, Elided, Outcome, Projection, Rung};
use verona_model::policy::{PolicySet, TransitionCost};
use verona_model::proposal::{
    Decision, InformedBy, Proposal, ProposalKind, ProposalSurface, Verdict,
};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::revision::{Trigger, TriggerKind};
use verona_model::scope::{ClosureDisposition, Declaration, Scope, ScopeDraft};
use verona_model::state::SessionState;
use verona_model::transition::{
    Append, ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, TransitionError, append,
    enter, finish,
};
use verona_tools::result::ToolResult;
use verona_types::BuiltinTool;

/// The trigger kind of the transition that opens a repair scope after a
/// check fails. Spec 8.6's trigger kinds are an open set, and this one is
/// recorded as [`TriggerKind::Other`].
pub(crate) const CHECK_FAILED: &str = "check_failed";

/// The trigger kind of the transition that finishes a repair scope after
/// its check passes. Like [`CHECK_FAILED`], it is a [`TriggerKind::Other`].
pub(crate) const CHECK_PASSED: &str = "check_passed";

pub(crate) fn changed_file(
    _tools: &verona_tools::registry::ToolRegistry,
    call: &ToolCallBlock,
    result: &ToolResult,
) -> bool {
    if call.name == BuiltinTool::ApplyPatch.name()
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
            BuiltinTool::from_name(&call.name),
            Some(
                BuiltinTool::Write
                    | BuiltinTool::Edit
                    | BuiltinTool::MultiEdit
                    | BuiltinTool::ApplyPatch
            )
        )
        && result
            .structured
            .as_ref()
            .and_then(|v| v["changed"].as_bool())
            != Some(false)
}

/// The command in a value of `checks.after_edit`.
fn parse(value: &toml::Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

/// Read the optional after-edit command from `execution`, the view that
/// [`Config::execution_settings`] gives.
///
/// # Errors
///
/// Returns an error if the configured command is not a nonempty string. It
/// names the key and where it is set.
pub fn configured(execution: &Config) -> Result<Option<&str>, ConfigError> {
    let key = CHECKS.key(["after_edit"]);
    let Some(value) = execution.get(&key) else {
        return Ok(None);
    };
    match parse(value) {
        Some(command) => Ok(Some(command)),
        None => Err(execution.invalid(key, "expected a nonempty command string")),
    }
}

/// Read the optional after-edit command that a session recorded.
pub(crate) fn command(recorded: &toml::Table) -> Result<Option<&str>, SettingsError> {
    CHECKS
        .key(["after_edit"])
        .lookup(recorded)
        .map(|value| parse(value).ok_or(SettingsError::InvalidCheck))
        .transpose()
}

pub(crate) fn policy_id() -> PolicyId {
    versioned("scope.after_edit_check")
}

#[expect(
    clippy::expect_used,
    reason = "every caller passes a literal name made of a-z, '.' and '_'"
)]
fn versioned(name: &str) -> PolicyId {
    PolicyId::new(name, 1).expect("valid built-in policy name")
}

fn policies(state: &SessionState) -> PolicySet {
    let mut set = crate::controls::session_policies(state).clone();
    set.scope_regime = policy_id();
    set.projection = versioned("scope.check_headline");
    set
}

// The template distinguishes this host policy from arbitrary harness goals,
// whose contracts can be other object formats.
const CHECK_TEMPLATE: &[u8] = br#"{"template":"verona.after_edit_check","version":1}"#;

pub(crate) fn is_repair_scope(scope: &Scope) -> bool {
    scope.goal_authority() == &ActorRef::Harness
        && scope.template_ref() == Some(ObjectRef::of(CHECK_TEMPLATE))
}

pub(crate) struct FrozenCheck {
    reference: ObjectRef,
    command: String,
    checkout: bool,
}

pub(crate) fn contract(s: &Session, scope: &Scope) -> Result<Option<FrozenCheck>, SettingsError> {
    let Some(reference) = scope
        .outcome_contract_ref()
        .filter(|_| is_repair_scope(scope))
    else {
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
            #[expect(
                clippy::expect_used,
                reason = "the reducer puts only recorded attempts on the stack"
            )]
            let attempt = state.attempts.get(frame.attempt_id).expect("stack attempt");
            let scope = state
                .scopes
                .get(attempt.scope_id)
                .ok_or(TransitionError::UnknownScope(attempt.scope_id))?;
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
            template_ref: Some(s.put(&verona_types::MediaType::JSON, CHECK_TEMPLATE)?),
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
                trigger: Some(self.trigger(CHECK_FAILED)),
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
                trigger: Some(self.trigger(CHECK_PASSED)),
                defined_by: self.at,
            },
            &rules,
            &s.env().ids.as_ref(),
        )?;
        crate::scope_tools::cost::record(s, self.state, &mut tx)?;
        Ok(tx)
    }
}
