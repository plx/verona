//! Legal cuts and stateless reasoning replay for the Responses API (#220).
//!
//! A function call and its output are separate Responses items linked by
//! `call_id`. Results may arrive in a different order, with ordinary items
//! between them. Each output must follow its own call and answer it once.
//! A protocol group is complete after all its calls have answers, including
//! an opening acknowledgment or the replacement result of a closed scope.
//!
//! [`LegalCut::validate`](verona_model::cut::LegalCut::validate) can cut before
//! the first item, after ordinary messages, and after complete tool rounds.
//! A cut within a round is legal if the entries added by the transition
//! complete it. An inspectable path may still end in an unanswered call.
//!
//! A retained original keeps its prefix and can replay its encrypted
//! reasoning. Removed entries leave the request. Copies and entries from a
//! different epoch carry copy provenance in the canonical request. [`lower`]
//! omits their bound blocks, and checks the binding against the target model
//! for original entries (data model §4.5). An added copy cannot replace an
//! assistant entry in an open round.
//!
//! [Function calling](https://developers.openai.com/api/docs/guides/function-calling) ·
//! [Stateless reasoning](https://developers.openai.com/api/docs/guides/reasoning#preserve-reasoning-without-stored-responses)
//!
//! [`lower`]: crate::lower::lower

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use verona_content::block::ContentBlock;
use verona_content::item::{Item, Role};
use verona_model::cut::{CutError, ProtocolRules, protocol_group};
use verona_model::entry::{ContextEntry, EntryBody};
use verona_model::id::{EntryId, ProtocolGroupId};

/// Responses cut rules for a map of entries to their lowered items. Supply
/// content entries and scope results, including a prospective scope result
/// that the transition is about to add. Host-only markers need no item.
/// For entries that expand into a trace, use [`group_complete_in`] on their
/// materialized sequence, as the engine does.
#[derive(Debug)]
pub struct ResponsesRules<'a, S = RandomState> {
    items: &'a HashMap<EntryId, Item, S>,
}

impl<'a, S: BuildHasher> ResponsesRules<'a, S> {
    /// Use the supplied immutable items to evaluate cuts on an entry tree.
    #[must_use]
    pub const fn new(items: &'a HashMap<EntryId, Item, S>) -> Self {
        Self { items }
    }

    fn materialized<'b>(
        &self,
        entries: &[&'b ContextEntry],
    ) -> Result<Vec<(&'b ContextEntry, &'a Item)>, CutError> {
        let mut materialized = Vec::new();
        for &entry in entries {
            if let Some(item) = self.items.get(&entry.id()) {
                materialized.push((entry, item));
            } else if matches!(
                entry.body,
                EntryBody::Content { .. } | EntryBody::ScopeResult { .. }
            ) {
                return Err(CutError::ProtocolInput {
                    entry: entry.id(),
                    reason: "Responses cut requires the lowered item".into(),
                });
            }
        }
        Ok(materialized)
    }
}

impl<S: BuildHasher> ProtocolRules for ResponsesRules<'_, S> {
    fn check_sequence(&self, entries: &[&ContextEntry]) -> Result<(), CutError> {
        let materialized = self.materialized(entries)?;
        if let Some(i) = invalid_prefix_item(
            materialized
                .iter()
                .map(|(e, item)| (protocol_group(e), *item)),
        ) {
            return Err(CutError::ProtocolInput {
                entry: materialized[i].0.id(),
                reason: "invalid Responses function call or output".into(),
            });
        }
        Ok(())
    }

    fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
        self.materialized(sequence).is_ok_and(|items| {
            group_complete_in(
                group,
                items.into_iter().map(|(e, item)| (protocol_group(e), item)),
            )
        })
    }
}

type Member<'a> = (Option<ProtocolGroupId>, &'a Item);

/// Check one group in a materialized sequence. A result outside any group
/// may answer a retained call, as happens when a scope collapses. Unrelated
/// open groups do not prevent this group's cut.
#[must_use]
pub fn group_complete_in<'a>(
    group: ProtocolGroupId,
    sequence: impl IntoIterator<Item = Member<'a>>,
) -> bool {
    let sequence: Vec<_> = sequence.into_iter().collect();
    let relevant: HashSet<_> = sequence
        .iter()
        .filter(|(g, _)| *g == Some(group))
        .flat_map(|(_, item)| {
            item.tool_calls()
                .map(|c| c.id.as_str())
                .chain(item.tool_results().map(|r| r.call_id.as_str()))
        })
        .collect();
    inspect_pairs(
        sequence.iter().copied(),
        |id| relevant.contains(id),
        Some(group),
        true,
    )
    .is_ok()
}

/// Whether a native trace is self-contained and may be replayed. Every
/// result must follow exactly one call, and every call must be answered.
#[must_use]
pub fn trace_rounds_complete(items: &[&Item]) -> bool {
    inspect_pairs(items.iter().map(|item| (None, *item)), |_| true, None, true).is_ok()
}

/// Index of the first materialized item containing an orphan output, a
/// repeated call or result, or a call/result with invalid attribution.
/// Pending calls are allowed in an in-progress path.
#[must_use]
pub fn invalid_prefix_item<'a>(sequence: impl IntoIterator<Item = Member<'a>>) -> Option<usize> {
    inspect_pairs(sequence, |_| true, None, false).err()
}

fn inspect_pairs<'a>(
    sequence: impl IntoIterator<Item = Member<'a>>,
    relevant: impl Fn(&str) -> bool,
    group: Option<ProtocolGroupId>,
    require_answers: bool,
) -> Result<(), usize> {
    let mut calls = HashMap::new();
    let mut answered = HashSet::new();
    for (at, (member, item)) in sequence.into_iter().enumerate() {
        for block in &item.content {
            match block {
                ContentBlock::ToolCall(call) if relevant(&call.id) => {
                    if item.role != Role::Assistant
                        || group.is_some() && member != group
                        || calls.insert(call.id.as_str(), (at, member)).is_some()
                    {
                        return Err(at);
                    }
                }
                ContentBlock::ToolResult(result) if relevant(&result.call_id) => {
                    let Some(&(call_at, origin)) = calls.get(result.call_id.as_str()) else {
                        return Err(at);
                    };
                    if item.role != Role::User
                        || call_at >= at
                        || member.is_some() && member != origin
                        || !answered.insert(result.call_id.as_str())
                    {
                        return Err(at);
                    }
                }
                _ => {}
            }
        }
    }
    if require_answers
        && let Some(at) = calls
            .iter()
            .filter(|(id, _)| !answered.contains(**id))
            .map(|(_, (at, _))| *at)
            .min()
    {
        return Err(at);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
