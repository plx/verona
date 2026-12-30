//! Prospective provider input at a single journal frontier (#623).

use std::collections::BTreeMap;

use verona_model::epoch::Epoch;
use verona_model::id::{EntryId, EpochId, ObjectRef, RevisionId, Seq};
use verona_model::invocation::InvocationInput;
use verona_model::state::SessionState;
use verona_provider::adapter::{
    LoweredRequest, OmittedBlocks, ProviderAdapter, SourceMap, Transformation,
};
use verona_store::objects::ObjectStore;
use verona_tokens::estimator::TokenEstimator;
use verona_types::BaselineTokens;

use super::{ApiError, SessionReader, transcript::read_object};
use crate::{
    prepare::{
        ModelConfig, PrepareError, RequestCosts, RequestPreamble, RequestView,
        select_with_positions,
    },
    scope_tools::materialize::{StoreMaterializer, recorded_dialect},
    session::track_epoch,
};

/// A fresh rendering of the selected context (spec 13.3). It has no
/// invocation ID or dispatch evidence. The body can contain private data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPreview {
    /// Selected context revision at the time of the read.
    pub head_revision_id: RevisionId,
    /// Inclusive journal frontier for the entire rendering.
    pub as_of_seq: Seq,
    /// Epoch containing this revision.
    pub epoch_id: EpochId,
    /// Immutable system and tool definitions used for selection.
    pub preamble_ref: ObjectRef,
    /// Prospective request bytes, source map and adapter transformations.
    pub lowered: LoweredRequest,
}

/// Why a session could not be rendered for the requested adapter.
#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    /// The session has no selected context yet.
    #[error("no selected context to preview")]
    NoContext,
    /// The journal or a recorded object could not be read.
    #[error(transparent)]
    Read(#[from] ApiError),
    /// Selection, materialization or provider validation failed.
    #[error(transparent)]
    Prepare(#[from] PrepareError),
}

impl SessionReader {
    /// Render the committed head using its recorded preamble and a caller's
    /// prospective model settings and adapter. This read uses fresh cache
    /// placement and no live tool delegation. It never dispatches, starts
    /// work, appends a notice or freezes a new invocation.
    ///
    /// The next live turn may select a different role, apply policy, measure
    /// fit or admit new inputs. While it replays reasoning, it also keeps the
    /// edit tools and the search that the reasoning was produced under. This
    /// read does not. For a historical invocation, read its frozen request
    /// with [`Self::object`] and check its recorded dispatch status.
    ///
    /// # Errors
    ///
    /// Returns [`PreviewError`] for a missing head, a read failure or a
    /// sequence the adapter cannot lower, such as a pending tool round.
    ///
    /// ```
    /// # use verona_core::{api::{PreviewError, SessionReader}, prepare::ModelConfig};
    /// # use verona_provider::adapter::ProviderAdapter;
    /// # fn show(reader: &SessionReader, adapter: &dyn ProviderAdapter) -> Result<(), PreviewError> {
    /// let view = reader.preview(&ModelConfig::new("demo"), adapter)?;
    /// println!("Revision {} through {}", view.head_revision_id, view.as_of_seq);
    /// # Ok(())
    /// # }
    /// ```
    pub fn preview(
        &self,
        config: &ModelConfig,
        adapter: &dyn ProviderAdapter,
    ) -> Result<ContextPreview, PreviewError> {
        // Observe initial and rebuilt epochs in the same read as the path.
        // A writer may advance before we even load the first object.
        let mut epoch = None;
        let state = self.state_observing(|event| track_epoch(&mut epoch, event))?;
        let (Some(epoch), Some(head_revision_id), Some(as_of_seq), Some(path)) = (
            epoch,
            state.head_revision_id,
            state.applied_through_seq,
            state.context.head(),
        ) else {
            return Err(PreviewError::NoContext);
        };
        let preamble: RequestPreamble = read_object(self.objects.as_ref(), epoch.preamble_ref)?;
        let materializer = StoreMaterializer::new(self.objects.as_ref())
            .with_state(&state)
            .with_dialect(adapter.dialect(&config.model));
        let view = RequestView {
            session_id: self.id(),
            epoch: &epoch,
            preamble: &preamble,
            path,
            config,
        };
        Ok(ContextPreview {
            head_revision_id,
            as_of_seq,
            epoch_id: epoch.id,
            preamble_ref: epoch.preamble_ref,
            lowered: view.preview(&materializer, adapter)?,
        })
    }
}

/// Counts what each entry on the live path of `state` adds to a request,
/// for an offline report (#943).
///
/// The counts come from the items that preparation selects. A scope result
/// costs what it lowers to: a placed message, the answer to the entering
/// call or a replayed trace. A tool result includes the notice that marks
/// its output as untrusted, when the epoch's preamble adds one.
///
/// Each entry is charged for all of its items. [`RequestCosts::count`]
/// instead files the archived items of a replayed trace under the entries
/// they came from. An entry that adds no item costs zero.
///
/// `epoch` is the record of the live path's epoch, which [`track_epoch`]
/// finds in the journal. `latest` is the invocation whose wire dialect and
/// model settings the count follows. Without one, the count uses the
/// Messages rules and each tool's default definition. Media counts as
/// recorded, before preparation converts any that an adapter cannot send.
///
/// A block that the adapter left out of the request of `latest` costs
/// nothing, such as the search results of another provider. An entry that
/// this request did not hold yet counts in full.
///
/// # Errors
///
/// [`PreviewError::NoContext`] when `state` has no live path,
/// [`PreviewError::Read`] when the epoch's preamble or the changes recorded
/// with `latest` cannot be read, and [`PreviewError::Prepare`] when no request
/// can carry the path.
pub fn entry_costs(
    store: &dyn ObjectStore,
    state: &SessionState,
    epoch: &Epoch,
    latest: Option<(&InvocationInput, &ModelConfig)>,
    estimator: &dyn TokenEstimator,
) -> Result<BTreeMap<EntryId, BaselineTokens>, PreviewError> {
    let path = state.context.head().ok_or(PreviewError::NoContext)?;
    let preamble: RequestPreamble = read_object(store, epoch.preamble_ref)?;
    let mut materializer = StoreMaterializer::new(store).with_state(state);
    // An empty model name matches no tool family.
    let mut config = &ModelConfig::new("");
    let mut omitted = OmittedBlocks::default();
    if let Some((input, settings)) = latest {
        materializer = materializer.with_dialect(recorded_dialect(input));
        config = settings;
        if let Some((changes, map)) = input.reported_transformations_ref.zip(input.source_map_ref) {
            let changes: Vec<Transformation> = read_object(store, changes)?;
            let map: SourceMap = read_object(store, map)?;
            omitted = OmittedBlocks::new(&changes, &map);
        }
    }
    let view = RequestView {
        session_id: epoch.session_id,
        epoch,
        preamble: &preamble,
        path,
        config,
    };
    let (built, positions) = select_with_positions(&view, &materializer)?;
    let mut items = built.request.items.iter();
    let mut counted = 0;
    let mut costs = BTreeMap::new();
    for entry in path.entries() {
        let through = positions[&entry.id()];
        let tokens = items
            .by_ref()
            .take(through - counted)
            .map(|item| RequestCosts::sent_tokens(item, &omitted, estimator))
            .sum();
        costs.insert(entry.id(), tokens);
        counted = through;
    }
    Ok(costs)
}
