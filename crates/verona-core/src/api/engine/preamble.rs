//! The preamble of a new session, for the model that it starts on (#1294, #1329).

use super::{children::InitialTask, storage};
use crate::{r#loop::Starting, prepare::RequestPreamble};
use std::sync::Arc;
use verona_protocol::event::ErrorInfo;
use verona_roles::resolve::Resolution;
use verona_types::time::Timestamp;

/// What the preamble of a new session depends on, for
/// [`EngineBuilder::preambles`](super::EngineBuilder::preambles).
#[derive(Debug, Clone, Copy)]
pub struct NewSession<'a> {
    /// The model that the session starts on.
    pub model: &'a Resolution,
    /// Whether the session can load a tool that its preamble defers, on any
    /// model. It needs `tool_search`, and on some models `call_tool`. A child
    /// can lack them, because of the tool list of its agent profile or of a
    /// parent's.
    pub loads_deferred_tools: bool,
}

type BuildPreamble = dyn Fn(NewSession<'_>) -> Result<RequestPreamble, ErrorInfo> + Send + Sync;

#[derive(Clone)]
pub(super) struct Preambles(pub(super) Arc<BuildPreamble>);

impl std::fmt::Debug for Preambles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Preambles")
    }
}

impl Preambles {
    /// The preamble for the model that the session starts on. A new child
    /// starts with `task`. `None` if no provider can serve the session, also
    /// when no provider is out.
    pub(super) fn for_session(
        &self,
        starting: &Starting,
        task: Option<&InitialTask>,
    ) -> Result<Option<RequestPreamble>, ErrorInfo> {
        let mut settings = starting.session.settings().map_err(storage)?;
        if let Some(task) = task
            && let Some(role) = &task.selection
        {
            settings = settings
                .with_child_role(role, &task.overrides)
                .map_err(storage)?;
        }
        let now = starting.session.env().clock.now();
        let candidates = |at| {
            let role = &settings.role;
            starting.providers.candidates_at(&settings, role, at)
        };
        // The first turn resolves the role again, and reports the error to the
        // client or to the parent. If only an outage is in the way, a later turn
        // runs on the model that the role has without the outage.
        let Ok(candidates) = candidates(now).or_else(|_| candidates(Timestamp::MAX)) else {
            return Ok(None);
        };
        (self.0)(NewSession {
            model: &candidates.primary,
            loads_deferred_tools: task.is_none_or(InitialTask::loads_deferred_tools),
        })
        .map(Some)
    }
}
