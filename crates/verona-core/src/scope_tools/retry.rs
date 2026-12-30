//! Handle resolution (#1302) and transactional retry placement (#113).

use super::goals::how_to_read;
use super::lifecycle::{DraftError, ScopeCall};
use super::materialize::StoreMaterializer;
use super::opening;
use crate::session::Session;
use std::collections::BTreeMap;
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, ProtocolGroupId};
use verona_model::refs::{EventRef, SourceRef};
use verona_model::retry::{EarlierClosure, Retry, RetryPlacement, retry};
use verona_model::scope::ClosureDisposition;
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

/// The handle that the model knows an open attempt by. Of two handles, the
/// lower number is the one the scope opened with. The other is a compaction's
/// own.
pub(super) fn opening_handle(
    handles: &BTreeMap<String, AttemptId>,
    attempt: AttemptId,
) -> Option<&str> {
    handles
        .iter()
        .filter(|(_, id)| **id == attempt)
        .map(|(handle, _)| handle.as_str())
        .min_by_key(|handle| (handle.len(), *handle))
}

/// The attempt that a handle names. The refusal of an unknown one lists the
/// open handles, because a command's scope opens without showing its own.
/// The model sees that one only after a compaction (#1352).
pub(super) fn named(s: &Session, handle: &str) -> Result<AttemptId, DraftError> {
    let handles = handles(s);
    if let Some(id) = handles.get(handle) {
        return Ok(*id);
    }
    let open = open_handles(s, &handles)?;
    Err(DraftError::Refuse(format!(
        "Unknown attempt handle {handle}. {open}"
    )))
}

/// Tells the model which handles name an open attempt.
pub(super) fn open_handles(
    s: &Session,
    handles: &BTreeMap<String, AttemptId>,
) -> Result<String, TransitionError> {
    let stack = s.state().context.stack()?;
    let open: Vec<_> = stack
        .frames()
        .iter()
        .filter_map(|frame| opening_handle(handles, frame.attempt_id))
        .collect();
    Ok(if open.is_empty() {
        "No attempt is open.".to_owned()
    } else {
        format!("Open attempts, outermost first: {}.", open.join(", "))
    })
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
            #[expect(
                clippy::unreachable,
                reason = "`decide` checks the arguments first, and the tool's schema allows only these three"
            )]
            _ => unreachable!("schema checks retry placement"),
        };
        let id = s.next_id();
        let scope = state
            .scopes
            .get(attempt.scope_id)
            .ok_or(TransitionError::UnknownScope(attempt.scope_id))?;
        let mut goal = opening::goal_text(s, scope, scope.shown_goal_ref())
            .map_err(|e| DraftError::Engine(Box::new(e)))?;
        let handle = format!("a{}", state.context.revisions().count() + 1);
        // A compaction can have taken away the call that states the full goal.
        if self.goals_readable && scope.goal_brief_ref().is_some() {
            goal = format!("{goal}\n{}", how_to_read(&handle));
        }
        let result = ToolResult::text(format!("Opened {handle}. {goal}"));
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
        let mut command = Retry {
            expected_head: state.head_revision_id,
            revision_id: s.next_id(),
            retry_of: target,
            placement,
            attempt_id: id,
            marker_id: s.next_id(),
            acknowledgment: Some(opening),
            lessons,
            initial: Vec::new(),
            decision,
            trigger: None,
            cost: None,
            defined_by: at,
        };
        let rules = mat.cut_rules();
        let ids = s.env().ids.as_ref();
        // What stays in view decides what the new attempt has to show again.
        let bare = retry(state, command.clone(), &rules, &ids)?;
        command.initial = opening::for_retry(s, attempt, id, &bare)
            .map_err(|e| DraftError::Engine(Box::new(e)))?;
        if command.initial.is_empty() {
            return Ok((bare, result));
        }
        let tx = retry(state, command, &rules, &ids)?;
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
