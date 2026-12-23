//! Handle resolution (#1302) and transactional retry placement (#113).

use super::lifecycle::{DraftError, ScopeCall};
use super::materialize::StoreMaterializer;
use crate::controls::read_object;
use crate::session::Session;
use std::collections::{BTreeMap, BTreeSet};
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_model::capability;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, ObjectRef, ProtocolGroupId};
use verona_model::refs::{EventRef, SourceRef};
use verona_model::retry::{EarlierClosure, Retry, RetryPlacement, retry};
use verona_model::rewind::copy_of;
use verona_model::scope::{ClosureDisposition, ScopeAttempt};
use verona_model::state::SessionState;
use verona_model::transition::{ContextTransition, LifecycleDecision, NewEntry, TransitionError};
use verona_tools::result::ToolResult;
use verona_types::error::ErrorChain;

/// Reconstruct the short opening handles from committed history, including
/// attempts which have already closed. Branches never reuse a revision.
///
/// A compaction continues every open attempt under a new id, all in one
/// revision, and shows the model no new handle. So a handle follows its
/// attempt through each `continues` link and names the latest one. The
/// compaction's own revision still names the innermost of them.
pub(super) fn handles(s: &Session) -> BTreeMap<String, AttemptId> {
    let state = s.state();
    let mut next = state.head_revision_id;
    let mut ordinal = state.context.revisions().count();
    let by_revision: BTreeMap<_, _> = state
        .attempts
        .attempts()
        .map(|a| (a.started_revision_id, a.id))
        .collect();
    let continued: BTreeMap<_, _> = state
        .attempts
        .attempts()
        .filter_map(|a| Some((a.continues?, a.id)))
        .collect();
    let mut handles = BTreeMap::new();
    while let Some(revision) = next.and_then(|id| state.context.revision(id)) {
        if let Some(mut id) = by_revision.get(&revision.id) {
            while let Some(successor) = continued.get(id) {
                id = successor;
            }
            handles.insert(format!("a{ordinal}"), *id);
        }
        ordinal = ordinal.saturating_sub(1);
        next = revision.previous_head;
    }
    handles
}

/// The attempt that a handle names. The refusal of an unknown one lists the
/// open handles, because a compaction takes the text that showed them out of
/// the model's view, and a command's scope opens without showing its own.
pub(super) fn named(s: &Session, handle: &str) -> Result<AttemptId, DraftError> {
    let handles = handles(s);
    if let Some(id) = handles.get(handle) {
        return Ok(*id);
    }
    let stack = s.state().context.stack()?;
    let open: Vec<_> = stack
        .frames()
        .iter()
        .filter_map(|frame| {
            // Of two handles, the lower number is the one the scope opened
            // with. The other is a compaction's own.
            handles
                .iter()
                .filter(|(_, id)| **id == frame.attempt_id)
                .map(|(handle, _)| handle.as_str())
                .min_by_key(|handle| (handle.len(), *handle))
        })
        .collect();
    let open = if open.is_empty() {
        "No attempt is open.".to_owned()
    } else {
        format!("Open attempts, outermost first: {}.", open.join(", "))
    };
    Err(DraftError::Refuse(format!(
        "Unknown attempt handle {handle}. {open}"
    )))
}

/// The attempt whose place `attempt` took: by a retry, by a handoff, or by
/// revising its goal, which only its opening marker records.
fn predecessor<'s>(state: &'s SessionState, attempt: &ScopeAttempt) -> Option<&'s ScopeAttempt> {
    let revised = || {
        let marker = attempt.opened_by?.entry_id;
        let marker = state.context.tree_containing(marker)?.get(marker)?;
        let EntryBody::ScopeSuccession {
            from_attempt_id, ..
        } = marker.body
        else {
            return None;
        };
        Some(from_attempt_id)
    };
    let id = attempt.retry_of.or(attempt.continues).or_else(revised)?;
    state.attempts.get(id)
}

/// Copies of what the scope opened with beside its goal: its manuals and, for
/// a command, the message that states its result contract (spec 11.4). They
/// lie in the first attempt's region, which has left the context or leaves
/// with this retry, so the new attempt starts with its own. At the head, the
/// parent may have loaded a manual since, and that one is not repeated.
fn opening_material(
    s: &Session,
    attempt: &ScopeAttempt,
    placement: &RetryPlacement,
    contract: Option<ObjectRef>,
) -> Vec<NewEntry> {
    let state = s.state();
    let mut first = attempt;
    while let Some(earlier) = predecessor(state, first) {
        first = earlier;
    }
    // A fold's attempt never opened, and what it adds belongs to the parent.
    if first.opened_by.is_none() {
        return Vec::new();
    }
    let in_view = match placement {
        RetryPlacement::AtHead => state.context.head().map_or_default(capability::active),
        RetryPlacement::ResumePoint(_) | RetryPlacement::InPlaceOfResult => BTreeSet::new(),
    };
    state
        .context
        .revision(first.started_revision_id)
        .into_iter()
        .flat_map(|opening| &opening.added)
        .filter_map(|id| state.context.tree_containing(*id)?.get(*id))
        .filter(|entry| match &entry.body {
            EntryBody::Capability { capability_ref, .. } => !in_view.contains(capability_ref),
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
            Some(handle) => named(s, handle),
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
                        .map_err(|e| DraftError::Refuse(ErrorChain::new(&e).to_string()))?,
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
        let initial = opening_material(s, attempt, &placement, scope.outcome_contract_ref());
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
                initial,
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
