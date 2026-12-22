//! Prospective provider input at a single journal frontier (#623).

use verona_model::id::{EpochId, ObjectRef, RevisionId, Seq};
use verona_provider::adapter::{LoweredRequest, ProviderAdapter};

use super::{ApiError, SessionReader, transcript::read_object};
use crate::{
    prepare::{ModelConfig, PrepareError, RequestPreamble, RequestView},
    scope_tools::materialize::StoreMaterializer,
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
