//! Directional comparisons of archived context paths and frozen inputs. Owned by #288.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::Serialize;
use serde_json::{Value, json};
use verona_model::{
    entry::{ContextEntry, EntryBody},
    id::{AttemptId, EntryId, InvocationId, RevisionId, SessionId},
    rebuild::Method,
    state::SessionState,
};

use super::{encoded_body, lookup_invocation, object, replay_through, write_json};

#[derive(Debug, Copy, Clone, Subcommand)]
pub(super) enum Target {
    /// Compare two revision paths in the selected session (defaults to the most recent).
    Revisions {
        before: RevisionId,
        after: RevisionId,
    },
    /// Compare two frozen inputs in this project, including their exact request bytes.
    Invocations {
        before: InvocationId,
        after: InvocationId,
    },
}

pub(super) fn show(
    out: &mut impl Write,
    json_output: bool,
    target: Target,
    project: &Path,
    sessions: &[SessionId],
    objects: &Path,
) -> Result<()> {
    match target {
        Target::Revisions { before, after } => {
            // The caller has checked that there is a selected session. Replaying at
            // each endpoint also supports a comparison that crosses an epoch boundary.
            let session = sessions[0];
            let mut methods = BTreeMap::new();
            let mut capture = |_: &SessionState, event: &verona_model::apply::AnyEvent| {
                if let verona_model::apply::AnyEvent::Known(e) = event
                    && let verona_model::apply::Payload::ContextTransitionCommitted(t) = &e.data
                    && let Some(r) = &t.rebuild
                {
                    methods.extend(r.derivation.iter().map(|d| (d.entry, d.how)));
                }
            };
            let old = replay_through(project, session, Some(before), &mut capture)?;
            let new = replay_through(project, session, Some(after), capture)?;
            let diff = RevisionDiff::between(session, &old, &new, &methods)?;
            if json_output {
                return write_json(
                    out,
                    &json!({"session_id":session, "before":before, "after":after,
                    "added":diff.added, "removed":diff.removed, "replacements":diff.replacements}),
                );
            }
            writeln!(out, "Revision {before} -> {after}")?;
            for (label, entries) in [("Removed", diff.removed), ("Added", diff.added)] {
                for entry in entries {
                    writeln!(out, "{label} {}  {}", entry.id(), entry.kind())?;
                }
            }
            for replacement in diff.replacements {
                writeln!(
                    out,
                    "Replacement ({}): {} -> {}",
                    replacement.kind,
                    ids(&replacement.before),
                    ids(&replacement.after)
                )?;
            }
            Ok(())
        }
        Target::Invocations { before, after } => {
            let (old_session, old) = lookup_invocation(project, sessions, before)?;
            let (new_session, new) = lookup_invocation(project, sessions, after)?;
            let old_fields = serde_json::to_value(&old.input)?;
            let new_fields = serde_json::to_value(&new.input)?;
            let fields = field_changes(&old_fields, &new_fields);
            let request = if old.input.request_ref == new.input.request_ref {
                None
            } else {
                let old = object(objects, old.input.request_ref)?;
                let new = object(objects, new.input.request_ref)?;
                byte_change(&old.bytes, &new.bytes).map(|(offset, removed, added)| {
                    json!({"offset":offset, "removed":encoded_body(removed), "added":encoded_body(added)})
                })
            };
            if json_output {
                return write_json(
                    out,
                    &json!({
                        "before":{"session_id":old_session,"invocation_id":before},
                        "after":{"session_id":new_session,"invocation_id":after}, "fields":fields, "request":request,
                    }),
                );
            }
            writeln!(out, "Invocation input {before} -> {after}")?;
            for change in fields {
                writeln!(
                    out,
                    "{}: {} -> {}",
                    change.field,
                    change
                        .before
                        .map_or_else(|| "(absent)".to_owned(), Value::to_string),
                    change
                        .after
                        .map_or_else(|| "(absent)".to_owned(), Value::to_string)
                )?;
            }
            if let Some(change) = request {
                writeln!(
                    out,
                    "Request at byte {}: {} -> {}",
                    change["offset"], change["removed"], change["added"]
                )?;
            } else {
                writeln!(out, "Request bytes identical")?;
            }
            Ok(())
        }
    }
}

fn ids(values: &[EntryId]) -> String {
    values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

struct RevisionDiff<'a> {
    added: Vec<&'a ContextEntry>,
    removed: Vec<&'a ContextEntry>,
    replacements: Vec<Replacement>,
}

#[derive(Serialize)]
struct Replacement {
    kind: &'static str,
    before: Vec<EntryId>,
    after: Vec<EntryId>,
}

impl<'a> RevisionDiff<'a> {
    fn between(
        session: SessionId,
        before: &'a SessionState,
        after: &'a SessionState,
        methods: &BTreeMap<EntryId, verona_model::rebuild::Method>,
    ) -> Result<Self> {
        let old = before
            .context
            .head()
            .context("missing earlier revision path")?;
        let new = after
            .context
            .head()
            .context("missing later revision path")?;
        let same_epoch = old.epoch_id() == new.epoch_id();
        let (removed, added) = if same_epoch {
            let prefix = old.common_prefix(new);
            (
                old.after(&prefix).context("invalid earlier prefix")?,
                new.after(&prefix).context("invalid later prefix")?,
            )
        } else {
            (old.entries(), new.entries())
        };
        let mut replacements = Vec::new();
        for (state, entries, other, reverse) in [
            (after, &added, &removed, false),
            (before, &removed, &added, true),
        ] {
            if other.is_empty() || entries.is_empty() {
                continue;
            }
            let candidates = other.iter().map(|e| e.id()).collect::<BTreeSet<_>>();
            for entry in entries {
                let (kind, mut sources) = if entry.base.is_copy() {
                    let sources = entry
                        .base
                        .derived_from
                        .iter()
                        .filter(|r| r.session_id == session)
                        .map(|r| r.entry_id)
                        .collect::<Vec<_>>();
                    let kind = match methods.get(&entry.id()) {
                        Some(Method::Authored) => "authored",
                        Some(Method::Merged) => "merged",
                        Some(Method::CoarserRung) => "coarser_rung",
                        Some(Method::Hoisted) => "hoisted",
                        Some(Method::Copy) | None => "copy",
                    };
                    (kind, sources)
                } else if same_epoch
                    && let EntryBody::ScopeResult {
                        represented_attempt_id,
                        ..
                    } = &entry.body
                {
                    covered_region(state, *represented_attempt_id)?
                } else {
                    continue;
                };
                sources.retain(|id| candidates.contains(id));
                if !sources.is_empty() {
                    let mut result = vec![entry.id()];
                    if reverse {
                        std::mem::swap(&mut sources, &mut result);
                    }
                    replacements.push(Replacement {
                        kind,
                        before: sources,
                        after: result,
                    });
                }
            }
        }
        Ok(Self {
            added,
            removed,
            replacements,
        })
    }
}

// A fold records its exact interval, including when it ended before the head.
// A forward-declared attempt instead gets its interval from the stack immediately
// before closure. A scope succession retains the original resume point.
fn covered_region(state: &SessionState, id: AttemptId) -> Result<(&'static str, Vec<EntryId>)> {
    let attempt = state
        .attempts
        .get(id)
        .context("scope result has no attempt")?;
    let tree = state.context.tree().context("missing entry tree")?;
    let (kind, path, start) = if let Some(range) = &attempt.covers {
        (
            "fold",
            tree.path_to(Some(range.through.entry_id))
                .context("missing end of fold")?,
            Some(range.after.entry_id),
        )
    } else {
        let closure = state.context.closure(id).context("missing scope closure")?;
        let previous = state
            .context
            .revisions()
            .find(|r| r.defined_by == closure.defined_by)
            .and_then(|r| r.previous_head)
            .and_then(|r| state.context.revision(r))
            .context("missing revision before scope closure")?;
        let path = tree
            .path_to(previous.head)
            .context("missing path before scope closure")?;
        let start = path
            .stack()?
            .find(id)
            .context("missing attempt before closure")?
            .resume_point;
        ("scope_result", path, start)
    };
    let prefix = path
        .prefix_through(start)
        .context("missing start of scope region")?;
    let entries = path
        .after(&prefix)
        .context("scope region is outside its path")?;
    Ok((kind, entries.into_iter().map(ContextEntry::id).collect()))
}

#[derive(Serialize)]
struct FieldChange<'a> {
    field: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<&'a Value>,
}

fn field_changes<'a>(before: &'a Value, after: &'a Value) -> Vec<FieldChange<'a>> {
    let before = before
        .as_object()
        .expect("InvocationInput serializes as an object");
    let after = after
        .as_object()
        .expect("InvocationInput serializes as an object");
    before
        .keys()
        .chain(after.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|field| {
            let before = before.get(field);
            let after = after.get(field);
            (before != after).then_some(FieldChange {
                field,
                before,
                after,
            })
        })
        .collect()
}

// One lossless splice. Byte offsets are valid for binary requests and preserve
// spelling, whitespace and duplicate keys in JSON provider requests.
fn byte_change<'a>(before: &'a [u8], after: &'a [u8]) -> Option<(usize, &'a [u8], &'a [u8])> {
    let prefix = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let left = &before[prefix..];
    let right = &after[prefix..];
    if left.is_empty() && right.is_empty() {
        return None;
    }
    let suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some((
        prefix,
        &left[..left.len() - suffix],
        &right[..right.len() - suffix],
    ))
}

#[cfg(test)]
mod tests {
    use super::byte_change;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn exact_splice_reconstructs_arbitrary_requests(
            prefix in prop::collection::vec(any::<u8>(), 0..25),
            removed in prop::collection::vec(any::<u8>(), 0..30),
            added in prop::collection::vec(any::<u8>(), 0..30),
            suffix in prop::collection::vec(any::<u8>(), 0..25),
        ) {
            let before = [&prefix[..], &removed, &suffix].concat();
            let after = [&prefix[..], &added, &suffix].concat();
            if let Some((offset, left, right)) = byte_change(&before, &after) {
                prop_assert_eq!(Some(left), before.get(offset..offset+left.len()));
                prop_assert_eq!([&before[..offset], right, &before[offset+left.len()..]].concat(), after);
            } else {
                prop_assert_eq!(before, after);
            }
        }
    }
}
