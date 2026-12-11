//! Check the layout's recorded sources, dispositions, and transformations (#241).
use super::{
    AttemptStack, BTreeSet, ContextEntry, ContextTransition, Disposition, EntryBody, Method,
    Record, Retention, SessionState, Style, TransitionError, invalid,
};
use crate::{carry::anchor_open, entry::CapabilityAction, refs::SourceRef};

pub(super) fn check_derivation(
    state: &SessionState,
    t: &ContextTransition,
    rec: &Record,
    after: &AttemptStack,
) -> Result<(), TransitionError> {
    let old = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let mut used = BTreeSet::new();
    let mut carried = BTreeSet::new();
    let mut omitted = BTreeSet::new();
    if rec.derivation.len() != t.entries.len() {
        return Err(invalid("missing layout derivation"));
    }
    for (entry, d) in t.entries.iter().zip(&rec.derivation) {
        if entry.id() != d.entry
            || entry.base.derived_from != d.from
            || d.from.is_empty()
            || state.context.tree_containing(entry.id()).is_some()
        {
            return Err(invalid(
                "each fresh entry needs its exact nonempty derivation",
            ));
        }
        let mut seen = BTreeSet::new();
        let mut sources = Vec::new();
        for source in &d.from {
            if source.session_id != rec.epoch.session_id || !seen.insert(source.entry_id) {
                return Err(invalid("foreign or repeated derivation source"));
            }
            let original = state
                .context
                .tree_containing(source.entry_id)
                .and_then(|tree| tree.get(source.entry_id))
                .ok_or_else(|| invalid("unknown derivation source"))?;
            sources.push(original);
            used.insert(source.entry_id);
        }
        if !valid_method(state, entry, d.how, &sources) {
            return Err(invalid("replacement does not match its derivation method"));
        }
        if d.how == Method::Copy {
            carried.insert(sources[0].id());
            if rec.style == Style::Handoff
                && !entry.body.is_scope_marker()
                && entry.base.retention.anchor().is_none()
            {
                return Err(invalid(
                    "handoff carries only retained entries and authored context",
                ));
            }
        }
        if rec.style == Style::Handoff && !matches!(d.how, Method::Copy | Method::Authored) {
            return Err(invalid("unexpected working detail in handoff"));
        }
    }
    let live: BTreeSet<_> = old.ids().into_iter().collect();
    for d in &rec.dropped {
        if d.entry.session_id != rec.epoch.session_id
            || !live.contains(&d.entry.entry_id)
            || !omitted.insert(d.entry.entry_id)
            || used.contains(&d.entry.entry_id)
        {
            return Err(invalid(
                "dropped entries must be distinct unrepresented live sources",
            ));
        }
        if d.disposition == Disposition::Rederivable
            && !state
                .context
                .tree()
                .and_then(|tree| tree.get(d.entry.entry_id))
                .is_some_and(|e| matches!(e.base.retention, Retention::Rederivable { .. }))
        {
            return Err(invalid("only triggered entries are rederivable"));
        }
    }
    for entry in old.iter_rev() {
        if !used.contains(&entry.id()) && !omitted.contains(&entry.id()) {
            return Err(invalid("live entry lacks a derivation or disposition"));
        }
        if entry
            .base
            .retention
            .anchor()
            .is_some_and(|a| anchor_open(a, after))
            && !carried.contains(&entry.id())
            && !handled(state, entry)
        {
            return Err(invalid(
                "an open anchor requires an exact carried copy or an accepted disposition",
            ));
        }
    }
    Ok(())
}

fn handled(state: &SessionState, entry: &ContextEntry) -> bool {
    let EntryBody::Content {
        source_refs,
        content_ref,
        ..
    } = &entry.body
    else {
        return false;
    };
    let mut messages = source_refs
        .iter()
        .filter_map(|s| match s {
            SourceRef::Message { message_id } => Some(*message_id),
            _ => None,
        })
        .peekable();
    messages.peek().is_some()
        && messages.all(|id| {
            state
                .inbox
                .get(id)
                .is_some_and(|m| m.received.content_ref == *content_ref && m.handled.is_some())
        })
}

fn valid_method(
    state: &SessionState,
    entry: &ContextEntry,
    how: Method,
    sources: &[&ContextEntry],
) -> bool {
    match how {
        Method::Copy => {
            matches!(sources, [original] if entry.base.retention == original.base.retention && (
                entry.body == original.body ||
                    matches!(entry.body, EntryBody::ScopeOpen {..}) && original.body.is_scope_marker()
            ))
        }
        Method::CoarserRung => {
            let [original] = sources else {
                return false;
            };
            let EntryBody::ScopeResult {
                represented_attempt_id: old,
                outcome_id,
                projection_id: from,
            } = original.body
            else {
                return false;
            };
            let EntryBody::ScopeResult {
                represented_attempt_id,
                outcome_id: new,
                projection_id: to,
            } = entry.body
            else {
                return false;
            };
            if old != represented_attempt_id
                || new != outcome_id
                || original.base.retention != entry.base.retention
            {
                return false;
            }
            let Some(outcome) = state.context.outcome(outcome_id) else {
                return false;
            };
            let rank = |id| {
                outcome
                    .projections
                    .iter()
                    .find(|p| p.id == id)?
                    .rung
                    .ladder_position()
            };
            rank(from).zip(rank(to)).is_some_and(|(a, b)| b > a)
        }
        Method::Hoisted => {
            matches!(
                entry.body,
                EntryBody::Capability {
                    action: CapabilityAction::Add,
                    ..
                }
            ) && sources
                .iter()
                .all(|s| s.body == entry.body && s.base.retention == entry.base.retention)
        }
        Method::Merged | Method::Authored => {
            matches!(&entry.body, EntryBody::Content {source_refs,protocol_group_id:None,..} if !source_refs.is_empty())
                && (how != Method::Merged || sources.len() >= 2)
        }
    }
}
