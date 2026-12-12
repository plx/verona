//! Policy-selected cut handles for rewind and retroactive fold (#113).

use super::{
    Command,
    lifecycle::{DraftError, ScopeCall},
    materialize::StoreMaterializer,
};
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::session::Session;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use verona_content::block::ToolCallBlock;
use verona_content::item::{Item, Role};
use verona_model::cut::{CutError, LegalCut};
use verona_model::entry::EntryBody;
use verona_model::fold::{Fold, fold};
use verona_model::id::{CheckpointId, EntryId};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::revision::{Trigger, TriggerKind};
use verona_model::rewind::{Rewind, rewind};
use verona_model::scope::{ClosureDisposition, Declaration, Scope, ScopeDraft};
use verona_model::transition::{ContextTransition, LifecycleDecision, NewEntry, TransitionError};
use verona_tools::result::ToolResult;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Offer {
    handle: String,
    label: String,
    after: Option<EntryId>,
    checkpoint: Option<CheckpointId>,
}

#[derive(Deserialize, Serialize)]
struct Offers {
    scope_cut_offers: Vec<Offer>,
}

impl ScopeCall<'_> {
    pub(super) fn offer_cuts(&self, s: &Session) -> Result<ToolResult, LoopError> {
        let choices = self.offers(s)?;
        let text = if choices.is_empty() {
            "No legal cuts are offered for this operation.".into()
        } else {
            choices
                .iter()
                .map(|o| format!("{}  {}", o.handle, o.label))
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(ToolResult::text(text).with_structured(
            serde_json::to_value(Offers {
                scope_cut_offers: choices,
            })
            .expect("cut receipt serializes"),
        ))
    }

    fn offers(&self, s: &Session) -> Result<Vec<Offer>, LoopError> {
        let state = s.state();
        let path = state.context.head().ok_or(LoopError::NoEpoch)?;
        let tree = state.context.tree().ok_or(LoopError::NoEpoch)?;
        let stack = state.context.stack()?;
        let mut candidates = Vec::new();
        for frame in stack.frames().iter().rev() {
            candidates.push((frame.resume_point, "Scope resume point".to_owned(), None));
        }
        for cp in self
            .checkpoints
            .iter()
            .rev()
            .filter(|c| c.epoch_id == path.epoch_id() && c.defined_by.session_id == s.id())
        {
            if let Some(label) = cp.label.as_ref().filter(|label| !label.trim().is_empty()) {
                candidates.push((cp.after, label.clone(), Some(cp.id)));
            }
        }
        // A peer or harness notice can be rendered in the user role too.
        // Look up the recorded sender, including for carried messages (#665).
        let request = path.iter_rev().find(|entry| {
            let EntryBody::Content { source_refs, .. } = &entry.body else {
                return false;
            };
            source_refs.iter().any(|source| match source {
                SourceRef::Message { message_id } => state
                    .inbox
                    .get(*message_id)
                    .is_some_and(|message| message.received.from == ActorRef::User),
                _ => false,
            })
        });
        if let Some(entry) = request {
            candidates.push((
                Some(entry.id()),
                "Start of the current user request".into(),
                None,
            ));
        }
        if let Some(after) = Self::corrected_call(s)? {
            candidates.push((
                Some(after),
                "Before a failed call that was corrected".into(),
                None,
            ));
        }
        let rules =
            StoreMaterializer::for_invocation(s.store(), state, Some(self.invocation)).cut_rules();
        let mut seen = HashSet::new();
        let mut offers = Vec::new();
        for (after, label, checkpoint) in candidates {
            if !seen.insert(after) || after == path.head_id() {
                continue;
            }
            let cut = match LegalCut::validate(tree, path, after, Vec::new(), &rules) {
                Ok(cut) => cut,
                Err(e @ CutError::ProtocolInput { .. }) => {
                    return Err(TransitionError::from(e).into());
                }
                Err(_) => continue,
            };
            if self.command == Command::Fold && (after.is_none() || cut.stack() != &stack) {
                continue;
            }
            offers.push(Offer {
                handle: format!("c{}.{}", s.head(), offers.len() + 1),
                label,
                after,
                checkpoint,
            });
        }
        Ok(offers)
    }

    /// The next invocation must repeat the failed tool with a changed argument
    /// and receive a successful result. Independent successes are not evidence.
    fn corrected_call(s: &Session) -> Result<Option<EntryId>, LoopError> {
        let path = s.state().context.head().ok_or(LoopError::NoEpoch)?;
        let mut failed: Option<(
            verona_model::id::ProtocolGroupId,
            ToolCallBlock,
            Option<EntryId>,
        )> = None;
        let mut offered = None;
        let mut current_parent = None;
        let mut last_group = None;
        for entry in path.entries() {
            let EntryBody::Content {
                content_ref,
                protocol_group_id: Some(group),
                ref source_refs,
                ..
            } = entry.body
            else {
                continue;
            };
            let item: Item = read_object(s, content_ref)?;
            if item.role == Role::Assistant {
                if last_group != Some(group) {
                    current_parent = entry.base.parent;
                    last_group = Some(group);
                }
                if let Some((_, ref old, _)) = failed
                    && !item
                        .tool_calls()
                        .any(|call| call.name == old.name && call.arguments != old.arguments)
                {
                    failed = None;
                }
            }
            for result in item.tool_results() {
                let Some(op) = source_refs
                    .iter()
                    .find_map(|r| {
                        if let SourceRef::Operation { operation_id } = r {
                            Some(*operation_id)
                        } else {
                            None
                        }
                    })
                    .and_then(|id| s.state().operations.get(id))
                else {
                    continue;
                };
                let call: ToolCallBlock = read_object(s, op.request_ref)?;
                if result.is_error {
                    failed = Some((group, call, current_parent));
                } else if let Some((prior, old, after)) = &failed
                    && *prior != group
                    && old.name == call.name
                    && old.arguments != call.arguments
                {
                    offered = *after;
                    failed = None;
                }
            }
        }
        Ok(offered)
    }

    fn selected(&self, s: &Session) -> Result<Offer, DraftError> {
        let sought = self.call.arguments["cut"].as_str().expect("validated cut");
        let current = self
            .offers(s)
            .map_err(|e| DraftError::Engine(Box::new(e)))?;
        let path = s.state().context.head().ok_or(TransitionError::NoEpoch)?;
        for e in path.iter_rev() {
            let EntryBody::Content { source_refs, .. } = &e.body else {
                continue;
            };
            for source in source_refs {
                let SourceRef::Operation { operation_id } = source else {
                    continue;
                };
                let Some(record) = s.state().operations.get(*operation_id) else {
                    continue;
                };
                let Some(reference) = record.result_ref else {
                    continue;
                };
                let request: serde_json::Value = read_object(s, record.request_ref)?;
                if request["name"] != self.call.name || request["arguments"].get("cut").is_some() {
                    continue;
                }
                let value: serde_json::Value = read_object(s, reference)?;
                let Ok(receipt) = serde_json::from_value::<Offers>(value["structured"].clone())
                else {
                    continue;
                };
                if let Some(offer) = receipt
                    .scope_cut_offers
                    .into_iter()
                    .find(|o| o.handle == sought)
                    && current
                        .iter()
                        .any(|c| c.after == offer.after && c.checkpoint == offer.checkpoint)
                {
                    return Ok(offer);
                }
            }
        }
        Err(DraftError::Refuse(format!(
            "Unknown or stale cut {sought}. Ask for the offered cuts again."
        )))
    }

    pub(super) fn cut(
        &self,
        s: &Session,
        at: EventRef,
        actor: &ActorRef,
        mut decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let chosen = self.selected(s)?;
        let trigger = Trigger {
            kind: TriggerKind::Manual,
            evidence: Vec::new(),
        };
        let state = s.state();
        let rules =
            StoreMaterializer::for_invocation(s.store(), state, Some(self.invocation)).cut_rules();
        let args = &self.call.arguments;
        if self.command == Command::Rewind {
            let retained = state
                .context
                .head()
                .and_then(|p| p.prefix_through(chosen.after))
                .ok_or(TransitionError::NoEpoch)?;
            let owner = retained
                .stack()
                .map_err(TransitionError::from)?
                .top()
                .map(|f| f.attempt_id);
            if let LifecycleDecision::Embedded { proposal, .. } = &mut decision {
                proposal.attempt_id = owner;
            }
            let lessons = args["lessons"]
                .as_str()
                .map(|text| -> Result<_, DraftError> {
                    Ok(NewEntry::new(
                        s.next_id(),
                        EntryBody::Content {
                            content_ref: s.put_json(&Item::text(Role::User, text))?,
                            source_refs: vec![SourceRef::Operation {
                                operation_id: self.operation,
                            }],
                            origin_attempt_id: owner,
                            protocol_group_id: None,
                        },
                    ))
                })
                .transpose()?
                .into_iter()
                .collect();
            let tx = rewind(
                state,
                Rewind {
                    expected_head: state.head_revision_id,
                    revision_id: s.next_id(),
                    after: chosen.after,
                    checkpoint: chosen.checkpoint,
                    lessons,
                    operations: BTreeMap::new(),
                    decision,
                    trigger,
                    cost: None,
                    defined_by: at,
                },
                &rules,
                &s.env().ids.as_ref(),
            )?;
            return Ok((tx, ToolResult::text("Rewound to the selected cut.")));
        }
        self.fold(s, at, actor, decision, &chosen, trigger)
    }

    fn fold(
        &self,
        s: &Session,
        at: EventRef,
        actor: &ActorRef,
        decision: LifecycleDecision,
        chosen: &Offer,
        trigger: Trigger,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let state = s.state();
        let rules =
            StoreMaterializer::for_invocation(s.store(), state, Some(self.invocation)).cut_rules();
        let args = &self.call.arguments;
        let after = chosen.after.ok_or_else(|| {
            DraftError::Refuse("A fold must keep an entry before its range.".into())
        })?;
        let scope = Scope::new(ScopeDraft {
            id: s.next_id(),
            goal_ref: s.put_json(&args["goal"])?,
            goal_brief_ref: None,
            outcome_contract_ref: None,
            signal_hints: vec![],
            goal_authority: actor.clone(),
            declared: Declaration::Retroactive,
            revises: None,
            template_ref: None,
            defined_by: at,
        });
        let attempt_id = s.next_id();
        let (mut outcome, mut projection_id) = self.outcome(
            s,
            attempt_id,
            at,
            args["narrative"].as_str(),
            args.get("structured"),
        )?;
        let trace = self.trace(s, after, actor, at)?;
        if args["rung"] == "trace" {
            projection_id = trace.id;
        }
        outcome.projections.push(trace);
        let disposition = ClosureDisposition::Completed;
        let rules = rules.with_outcome(&outcome, disposition);
        let tx = fold(
            state,
            Fold {
                expected_head: state.head_revision_id,
                revision_id: s.next_id(),
                after,
                through: None,
                checkpoint: chosen.checkpoint,
                scope,
                attempt_id,
                disposition,
                reason_ref: None,
                outcome: outcome.clone(),
                projection_id,
                result_entry_id: s.next_id(),
                decision,
                trigger,
                cost: None,
                defined_by: at,
            },
            &rules,
            &s.env().ids.as_ref(),
        )?;
        Ok((tx, ToolResult::text("Folded the selected work.")))
    }
}
