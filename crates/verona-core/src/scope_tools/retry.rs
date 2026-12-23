//! Handle resolution and transactional retry placement (#113).

use super::lifecycle::{DraftError, ScopeCall};
use super::materialize::StoreMaterializer;
use crate::controls::read_object;
use crate::session::Session;
use std::collections::BTreeMap;
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, ObjectRef, ProtocolGroupId};
use verona_model::refs::{EventRef, SourceRef};
use verona_model::retry::{EarlierClosure, Retry, RetryPlacement, retry};
use verona_model::rewind::copy_of;
use verona_model::scope::{ClosureDisposition, ScopeAttempt};
use verona_model::transition::{ContextTransition, LifecycleDecision, NewEntry, TransitionError};
use verona_tools::result::ToolResult;

/// Reconstruct the short opening handles from committed history, including
/// attempts which have already closed. Branches never reuse a revision.
pub(super) fn handles(s: &Session) -> BTreeMap<String, AttemptId> {
    let state = s.state();
    let mut next = state.head_revision_id;
    let mut ordinal = state.context.revisions().count();
    let by_revision: BTreeMap<_, _> = state
        .attempts
        .attempts()
        .map(|a| (a.started_revision_id, a.id))
        .collect();
    let mut handles = BTreeMap::new();
    while let Some(revision) = next.and_then(|id| state.context.revision(id)) {
        if let Some(id) = by_revision.get(&revision.id) {
            handles.insert(format!("a{ordinal}"), *id);
        }
        ordinal = ordinal.saturating_sub(1);
        next = revision.previous_head;
    }
    handles
}

/// Copies of what the scope opened with beside its goal: its manuals and, for
/// a command, the message that states its result contract (spec 11.4). They
/// lie in the first attempt's region, which has left the context or leaves
/// with this retry, so the new attempt starts with its own.
fn opening_material(
    s: &Session,
    attempt: &ScopeAttempt,
    contract: Option<ObjectRef>,
) -> Vec<NewEntry> {
    let state = s.state();
    let mut first = attempt;
    while let Some(earlier) = first
        .retry_of
        .or(first.continues)
        .and_then(|id| state.attempts.get(id))
    {
        first = earlier;
    }
    // A fold's attempt never opened, and what it adds belongs to the parent.
    if first.opened_by.is_none() {
        return Vec::new();
    }
    state
        .context
        .revision(first.started_revision_id)
        .into_iter()
        .flat_map(|opening| &opening.added)
        .filter_map(|id| state.context.tree_containing(*id)?.get(*id))
        .filter(|entry| match &entry.body {
            EntryBody::Capability { .. } => true,
            EntryBody::Content { source_refs, .. } => {
                contract.is_some_and(|object| source_refs.contains(&SourceRef::Object { object }))
            }
            EntryBody::ScopeOpen { .. }
            | EntryBody::ScopeSuccession { .. }
            | EntryBody::ScopeResult { .. } => false,
        })
        .map(|entry| copy_of(s.id(), entry, s.next_id()))
        .collect()
}

impl ScopeCall<'_> {
    pub(super) fn retry_target(
        &self,
        s: &Session,
        top: Option<AttemptId>,
    ) -> Result<AttemptId, DraftError> {
        match self.call.arguments.get("attempt").and_then(|v| v.as_str()) {
            Some(handle) => handles(s)
                .get(handle)
                .copied()
                .ok_or_else(|| DraftError::Refuse(format!("Unknown attempt handle {handle}."))),
            None => top.ok_or_else(|| {
                DraftError::Refuse(
                    "Supply the earlier attempt handle when no attempt is open.".into(),
                )
            }),
        }
    }

    pub(super) fn retry(
        &self,
        s: &Session,
        at: EventRef,
        top: Option<AttemptId>,
        decision: LifecycleDecision,
    ) -> Result<(ContextTransition, ToolResult), DraftError> {
        let args = &self.call.arguments;
        let target = self.retry_target(s, top)?;
        let state = s.state();
        let attempt = state
            .attempts
            .get(target)
            .ok_or_else(|| DraftError::Refuse(format!("Unknown attempt {target}.")))?;
        let mode = args["placement"]
            .as_str()
            .unwrap_or(if state.context.is_closed(target) {
                "result"
            } else {
                "resume"
            });
        let mat = StoreMaterializer::for_invocation(s.store(), state, Some(self.invocation));
        let (placement, call) = match mode {
            "resume" | "result" => {
                let placement = if mode == "result" {
                    RetryPlacement::InPlaceOfResult
                } else {
                    RetryPlacement::ResumePoint(Box::new(EarlierClosure {
                        disposition: ClosureDisposition::Abandoned,
                        reason_ref: None,
                        outcome: None,
                        operations: Vec::new(),
                    }))
                };
                (
                    placement,
                    mat.opening_answer(target)
                        .map_err(|e| DraftError::Refuse(e.to_string()))?,
                )
            }
            "head" => (
                RetryPlacement::AtHead,
                self.group.map(|g| (self.call.id.clone(), g)),
            ),
            _ => unreachable!("schema checks retry placement"),
        };
        let id = s.next_id();
        let scope = state
            .scopes
            .get(attempt.scope_id)
            .ok_or(TransitionError::UnknownScope(attempt.scope_id))?;
        let brief: String = read_object(s, scope.shown_goal_ref())?;
        let result = ToolResult::text(format!(
            "Opened a{}. {brief}",
            state.context.revisions().count() + 1
        ));
        let (group, shown) = match call {
            Some((call, group)) => (
                Some(group),
                Item::user(vec![
                    ToolResultBlock::new(call, vec![ContentBlock::text(result.joined_text())])
                        .into(),
                ]),
            ),
            None => (None, Item::text(Role::User, result.joined_text())),
        };
        let opening = self.content(s, id, &shown, group)?;
        let lessons = args
            .get("lessons")
            .and_then(|v| v.as_str())
            .map(|text| self.content(s, id, &Item::text(Role::User, text), None))
            .transpose()?
            .into_iter()
            .collect();
        let tx = retry(
            state,
            Retry {
                expected_head: state.head_revision_id,
                revision_id: s.next_id(),
                retry_of: target,
                placement,
                attempt_id: id,
                marker_id: s.next_id(),
                acknowledgment: Some(opening),
                lessons,
                initial: opening_material(s, attempt, scope.outcome_contract_ref()),
                decision,
                trigger: None,
                cost: None,
                defined_by: at,
            },
            &mat.cut_rules(),
            &s.env().ids.as_ref(),
        )?;
        Ok((tx, result))
    }

    fn content(
        &self,
        s: &Session,
        attempt: AttemptId,
        item: &Item,
        group: Option<ProtocolGroupId>,
    ) -> Result<NewEntry, DraftError> {
        Ok(NewEntry::new(
            s.next_id(),
            EntryBody::Content {
                content_ref: s.put_json(item)?,
                source_refs: vec![SourceRef::Operation {
                    operation_id: self.operation,
                }],
                origin_attempt_id: Some(attempt),
                protocol_group_id: group,
            },
        ))
    }
}
