//! Exact provider input with dispatch evidence at a journal position (#679).

use std::fmt;
use verona_model::{
    id::{InvocationId, Seq},
    invocation::InvocationRecord,
};
use verona_provider::adapter::SourceMap;

use super::{ApiError, SessionReader};

/// An invocation as recorded through a particular event (spec 13.3).
/// Both the request and its source map can contain private session data.
#[derive(Clone, PartialEq, Eq)]
pub struct FrozenInvocation {
    /// Inclusive journal position used to read the dispatch history.
    pub as_of_seq: Seq,
    /// The input references and dispatch evidence available at that position.
    pub record: InvocationRecord,
    /// Exact stored request body, which need not be UTF-8.
    pub request: Vec<u8>,
    /// Original mappings, or `None` when no map was recorded.
    pub source_map: Option<SourceMap>,
}

impl fmt::Debug for FrozenInvocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrozenInvocation")
            .field("as_of_seq", &self.as_of_seq)
            .field("invocation_id", &self.record.invocation_id())
            .field("status", &self.record.status)
            .field("request_len", &self.request.len())
            .finish_non_exhaustive()
    }
}

impl SessionReader {
    /// Read a frozen invocation through the given event, inclusive. Returns
    /// `None` if this session had no such invocation at that position.
    ///
    /// A prepared input alone does not establish receipt. Check
    /// [`InvocationRecord::model_received`] for evidence at this position.
    /// Unlike [`Self::preview`], this read never calls a provider adapter.
    /// Use [`Self::object`] for an output referenced by the returned record.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::state_at`] or an error if the request
    /// or a recorded source map cannot be read or decoded.
    pub fn invocation_at(
        &self,
        id: InvocationId,
        through: Seq,
    ) -> Result<Option<FrozenInvocation>, ApiError> {
        let Some(record) = self.state_at(through)?.invocations.get(id).cloned() else {
            return Ok(None);
        };
        let request = self.object(record.input.request_ref)?.bytes;
        let source_map = record
            .input
            .source_map_ref
            .map(|reference| {
                let object = self.object(reference)?;
                // A type error can quote the offending value. Keep its location
                // for diagnosis, but never put private map bytes into the error.
                serde_json::from_slice(&object.bytes).map_err(|error| {
                    ApiError::Json(serde::de::Error::custom(format_args!(
                        "invalid source map for invocation {id} at line {} column {}",
                        error.line(),
                        error.column()
                    )))
                })
            })
            .transpose()?;
        Ok(Some(FrozenInvocation {
            as_of_seq: through,
            record,
            request,
            source_map,
        }))
    }
}
