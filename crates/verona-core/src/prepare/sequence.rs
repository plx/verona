//! Shared sequence materialization for cuts and frozen requests. Owned by #403.

use std::collections::{HashMap, HashSet};

use verona_content::block::ToolResultBlock;
use verona_content::item::Item;
use verona_model::cut::protocol_group;
use verona_model::entry::{CapabilityAction, ContextEntry, EntryBody};
use verona_model::id::{EntryId, EpochId, ObjectRef, ProtocolGroupId};
use verona_model::refs::SourceRef;
use verona_provider::request::{Provenance, RequestItem};
use verona_types::ToolCallId;

use super::{
    Materialize, MaterializeError, ResultLowering, ScopeResultRef, entry_source, placed_source,
    split_occurrence,
};

/// A materialized request item, the journal sources it represents, and
/// its protocol group for cut validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedItem {
    /// Canonical content, exact provider source, and copy provenance.
    pub request: RequestItem,
    /// Additional immutable sources, such as a selected entry or a fact's note event.
    pub sources: Vec<SourceRef>,
    /// The archived call group this item belongs to, when any.
    pub group: Option<ProtocolGroupId>,
}

impl MaterializedItem {
    pub(crate) fn entry(entry: &ContextEntry, item: Item, sources: Vec<SourceRef>) -> Self {
        Self {
            request: RequestItem::new(entry_source(entry.id()), item),
            sources,
            group: protocol_group(entry),
        }
    }
}

struct Segment {
    manual: Option<ObjectRef>,
    items: Vec<MaterializedItem>,
    cached: Option<Vec<MaterializedItem>>,
    trace: bool,
}

impl Segment {
    fn placed(items: Vec<MaterializedItem>) -> Self {
        Self {
            manual: None,
            items,
            cached: None,
            trace: false,
        }
    }
}

pub(crate) fn materialize(
    sequence: &[&ContextEntry],
    epoch: EpochId,
    materializer: &dyn Materialize,
) -> Result<Vec<Vec<MaterializedItem>>, (EntryId, MaterializeError)> {
    let mut segments = Vec::with_capacity(sequence.len());
    for &entry in sequence {
        let mut segment = segment(entry, materializer).map_err(|e| (entry.id(), e))?;
        if entry.base.is_copy() || entry.base.epoch_id != epoch {
            for item in segment
                .items
                .iter_mut()
                .chain(segment.cached.iter_mut().flatten())
            {
                item.request.provenance = Provenance::Copy;
            }
        }
        segments.push(segment);
    }
    show_manuals_once(sequence, &mut segments, epoch, materializer)?;
    if !segments.iter().any(|s| s.trace) {
        return Ok(segments.into_iter().map(|s| s.items).collect());
    }
    // A later call must never rewrite an earlier native trace. In
    // particular, retained signed reasoning was generated under that prefix.
    let mut calls = HashSet::new();
    for (entry, segment) in sequence.iter().zip(&mut segments) {
        let selected = call_ids(&segment.items);
        if segment.trace && selected.iter().any(|id| calls.contains(id)) {
            segment.items = segment
                .cached
                .take()
                .ok_or_else(|| (entry.id(), MaterializeError::RepeatedCall))?;
        } else {
            calls.extend(selected);
        }
    }
    // Adapters require unique request source keys. Distinct placements can
    // refer to one archived entry or note; retain that identity in every key.
    let mut occurrences = HashMap::new();
    for item in segments.iter_mut().flat_map(|s| &mut s.items) {
        let (base, _) = split_occurrence(&item.request.source);
        let count = occurrences.entry(base.to_owned()).or_insert(0_usize);
        item.request.source = placed_source(base, *count);
        *count += 1;
    }
    Ok(segments.into_iter().map(|s| s.items).collect())
}

/// A command opening records even the guidance it inherits, for rebuilds
/// (#1320). Only reuse a placement the adapter delivered in full. Keep
/// explicit activations separate from consultations when checking receipts
/// even though they show the same instructions (#1586).
fn show_manuals_once(
    sequence: &[&ContextEntry],
    segments: &mut [Segment],
    epoch: EpochId,
    materializer: &dyn Materialize,
) -> Result<(), (EntryId, MaterializeError)> {
    let mut shown = HashMap::<ObjectRef, (ObjectRef, usize)>::new();
    let mut delivered = None;
    let mut opening = None;
    for (index, entry) in sequence.iter().enumerate() {
        if entry.body.is_scope_marker() {
            opening = Some(entry.base.defined_by);
        }
        let EntryBody::Capability {
            action,
            capability_ref,
        } = entry.body
        else {
            continue;
        };
        let key = segments[index].manual.unwrap_or(capability_ref);
        if action == CapabilityAction::Remove {
            if shown.get(&key).is_some_and(|(r, _)| *r == capability_ref) {
                shown.remove(&key);
            }
            continue;
        }
        let Some(manual) = segments[index].manual else {
            continue;
        };
        if let Some(&(reference, earlier)) = shown.get(&manual) {
            if opening == Some(entry.base.defined_by) && reference == capability_ref {
                if delivered.is_none() {
                    delivered = Some(
                        materializer
                            .delivered_manuals(epoch)
                            .map_err(|e| (entry.id(), e))?,
                    );
                }
                if delivered
                    .as_ref()
                    .is_some_and(|ids| ids.contains(&sequence[earlier].id()))
                {
                    segments[index].items.clear();
                    continue;
                }
            }
            segments[earlier].items.clear();
        }
        shown.insert(manual, (capability_ref, index));
    }
    Ok(())
}

fn call_ids(items: &[MaterializedItem]) -> Vec<ToolCallId> {
    items
        .iter()
        .flat_map(|item| item.request.item.tool_calls().map(|call| call.id.clone()))
        .collect()
}

fn segment(
    entry: &ContextEntry,
    materializer: &dyn Materialize,
) -> Result<Segment, MaterializeError> {
    let single = |item| Segment::placed(vec![MaterializedItem::entry(entry, item, Vec::new())]);
    Ok(match &entry.body {
        EntryBody::ScopeOpen { .. } | EntryBody::ScopeSuccession { .. } => {
            Segment::placed(Vec::new())
        }
        EntryBody::Content {
            content_ref,
            source_refs,
            ..
        } => Segment::placed(vec![MaterializedItem::entry(
            entry,
            materializer.content(entry, content_ref)?,
            source_refs.clone(),
        )]),
        EntryBody::Capability {
            action,
            capability_ref,
        } => materializer
            .capability_placement(entry, *action, capability_ref)?
            .map_or_else(
                || Segment::placed(Vec::new()),
                |(request, identity)| {
                    let manual = request.tool_load.is_none().then_some(identity);
                    let mut placed = Segment::placed(vec![MaterializedItem {
                        request,
                        sources: vec![SourceRef::Object {
                            object: *capability_ref,
                        }],
                        group: protocol_group(entry),
                    }]);
                    placed.manual = manual;
                    placed
                },
            ),
        EntryBody::ScopeResult {
            represented_attempt_id,
            outcome_id,
            projection_id,
        } => {
            match materializer.scope_result(
                entry,
                ScopeResultRef {
                    represented_attempt_id: *represented_attempt_id,
                    outcome_id: *outcome_id,
                    projection_id: *projection_id,
                },
            )? {
                ResultLowering::Placed(item) => single(item),
                ResultLowering::AnswersCall {
                    call_id,
                    content,
                    is_error,
                } => {
                    let mut result = ToolResultBlock::new(call_id, content);
                    result.is_error = is_error;
                    single(Item::user(vec![result.into()]))
                }
                ResultLowering::Trace { native, cached } => Segment {
                    manual: None,
                    items: native,
                    cached,
                    trace: true,
                },
            }
        }
    })
}
