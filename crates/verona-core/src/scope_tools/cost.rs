//! Estimated cost of an accepted scope cut (spec 4.5, 17, #117 and #654).

use super::materialize::{StoreMaterializer, recorded_dialect};
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::prepare::{
    FrozenModelConfig, PrepareError, RequestCosts, RequestView, entry_of, select_with_positions,
    sequence,
};
use crate::session::Session;
use std::collections::BTreeSet;
use verona_content::block::ContentBlock;
use verona_content::item::Item;
use verona_model::entry::EntryBody;
use verona_model::id::EntryId;
use verona_model::policy::TransitionCost;
use verona_model::refs::EntryRef;
use verona_model::state::SessionState;
use verona_model::transition::{ContextTransition, TransitionClass};
use verona_model::tree::Path;
use verona_provider::adapter::{OmittedBlocks, SourceMap, Transformation};
use verona_provider::request::Provenance;
use verona_tokens::heuristic::HeuristicEstimator;
use verona_types::BilledTokens;

/// Run after validation, while the old path and its frozen requests are
/// still in view. Replaying the event never needs to run the estimator.
pub(crate) fn record(
    s: &Session,
    state: &SessionState,
    tx: &mut ContextTransition,
) -> Result<(), LoopError> {
    if tx.class == TransitionClass::CutAndExtend && tx.cost.is_none() {
        tx.cost = Some(estimate(s, state, tx)?);
    }
    Ok(())
}

#[expect(
    clippy::expect_used,
    reason = "record runs after the transition was validated against the live path, so its basis is on that path and its result outcome has a closure"
)]
fn estimate(
    s: &Session,
    state: &SessionState,
    tx: &ContextTransition,
) -> Result<TransitionCost, LoopError> {
    let mut cost = TransitionCost::default();
    let live = state.context.head().ok_or(LoopError::EmptyContext)?;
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

    let latest = state
        .invocations
        .records()
        .filter(|r| r.model_received() && r.input.epoch_id == live.epoch_id())
        .max_by_key(|r| r.input.observed_through_seq);
    let Some(input) = latest.map(|r| &r.input) else {
        return Ok(cost);
    };

    // A carried entry changes position. A retained entry only loses its
    // cached prefix if a later mark was removed and no surviving mark
    // still covers it. Marks are recorded in request order.
    let materializer = StoreMaterializer::new(s.store())
        .with_state(state)
        .with_dialect(recorded_dialect(input));
    let copies = copied_entries(s, &prefix, tx, materializer)?;
    let marks = input.cache_marks.as_deref().unwrap_or_default();
    if copies.is_empty() && marks.is_empty() {
        return Ok(cost);
    }

    // Only count materialized items from the last request. Newly added
    // results, unsent corrections and structural markers cost nothing again.
    let context = &state.context;
    let original = context
        .revision(input.context_revision_id)
        .and_then(|revision| context.tree()?.path_to(revision.head))
        .ok_or(LoopError::EmptyContext)?;
    let frozen: FrozenModelConfig = read_object(s, input.model_config_ref)?;
    let preamble = read_object(s, input.preamble_ref)?;
    let (built, positions) = select_with_positions(
        &RequestView {
            session_id: s.id(),
            epoch: s.epoch().ok_or(LoopError::NoEpoch)?,
            preamble: &preamble,
            path: &original,
            config: &frozen.config,
        },
        &materializer,
    )?;
    // The retained portion is a range of *items*. A scope result can
    // expand to several items whose source IDs are outside the live path.
    let shared = prefix
        .common_prefix(&original)
        .head_id()
        .map_or(0, |head| positions[&head]);
    let (kept, removed) = built.item_entries.split_at(shared);
    let marked: BTreeSet<_> = marks.iter().map(|mark| mark.entry_id).collect();
    let covered = if removed.iter().any(|id| marked.contains(id)) {
        kept.iter()
            .rposition(|id| marked.contains(id))
            .map_or(0, |last| last + 1)
    } else {
        shared
    };
    let estimator = HeuristicEstimator::default();
    // What the last request left out, the next one leaves out too.
    let mut omitted = match input.reported_transformations_ref.zip(input.source_map_ref) {
        Some((changes, map)) => {
            let changes: Vec<Transformation> = read_object(s, changes)?;
            let map: SourceMap = read_object(s, map)?;
            OmittedBlocks::new(&changes, &map)
        }
        None => OmittedBlocks::default(),
    };
    let mut billed_again = BilledTokens::ZERO;
    for (index, (id, item)) in built
        .item_entries
        .into_iter()
        .zip(built.request.items)
        .enumerate()
    {
        let carried = copies.contains(&id);
        if !carried && !(covered..shared).contains(&index) {
            continue;
        }
        if carried || item.provenance == Provenance::Copy {
            for (position, block) in item.item.content.iter().enumerate() {
                if block.is_provider_bound() {
                    omitted.insert(item.source.clone(), position);
                }
            }
        }
        // Each re-billed item adds its offline cost to the next request.
        // Calibration is additive, so that moves the billed count by the
        // same amount.
        billed_again = billed_again.saturating_add(
            RequestCosts::sent_tokens(&item, &omitted, &estimator).as_marginal_billed(),
        );
    }
    cost.tokens_billed_again = billed_again.get();
    Ok(cost)
}

// An anchored copy names its source directly. A trace can also replay
// archived items, but only if that rung was selected and the native rounds
// fit. Ask the ordinary placement code so a cached rendering counts as new.
#[expect(
    clippy::expect_used,
    reason = "record runs after the transition was validated against the live path, so its basis is on that path and its result outcome has a closure"
)]
fn copied_entries(
    s: &Session,
    prefix: &Path,
    tx: &ContextTransition,
    materializer: StoreMaterializer<'_>,
) -> Result<BTreeSet<EntryId>, LoopError> {
    let mut copies: BTreeSet<_> = tx
        .entries
        .iter()
        .flat_map(|entry| &entry.base.derived_from)
        .filter(|source| source.session_id == s.id())
        .map(|source| source.entry_id)
        .collect();
    let Some(outcome) = tx.outcomes.iter().find(|outcome| {
        outcome
            .projections
            .iter()
            .any(|p| !p.selected_entries.is_empty())
    }) else {
        return Ok(copies);
    };
    let closure = tx
        .closed
        .iter()
        .find(|c| c.outcome_id == Some(outcome.id))
        .expect("validated result has a closure");
    let rules = materializer
        .cut_rules()
        .with_outcome(outcome, closure.disposition);
    let mut entries = prefix.entries();
    let retained = entries.len();
    entries.extend(&tx.entries);
    let placed = sequence::materialize(&entries, prefix.epoch_id(), &rules)
        .map_err(|(entry, error)| PrepareError::Materialize { entry, error })?;
    for item in placed.into_iter().skip(retained).flatten() {
        if item.request.provenance == Provenance::Copy
            && let Some(source) = entry_of(&item.request.source)
        {
            copies.insert(source);
        }
    }
    Ok(copies)
}
