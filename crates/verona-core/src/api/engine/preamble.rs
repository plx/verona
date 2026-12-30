//! The preamble of a new session, for the model that it starts on (#1294, #1328, #1329, #1330).

use super::{children::InitialTask, storage};
use crate::{r#loop::Starting, prepare::RequestPreamble};
use std::{collections::BTreeSet, sync::Arc};
use verona_context::tool_search;
use verona_protocol::event::ErrorInfo;
use verona_roles::resolve::Resolution;
use verona_types::time::Timestamp;

/// What the preamble of a new session depends on, for
/// [`EngineBuilder::preambles`](super::EngineBuilder::preambles).
#[derive(Debug, Clone, Copy)]
pub struct NewSession<'a> {
    /// The model that the session starts on.
    pub model: &'a Resolution,
    /// The only tools that the session may use, or `None` without a limit. A
    /// child has a limit if its agent profile or a parent's lists tools. The
    /// engine removes the definitions of other tools from the preamble, but it
    /// cannot see where the host's system prompt describes one (#1330).
    ///
    /// The limit names `tool_search` and `call_tool` too, even if the profile's
    /// list leaves them out, unless a deny-list names them. The child then gets
    /// them only if the preamble defers another tool in the limit.
    pub tools: Option<&'a BTreeSet<String>>,
}

impl NewSession<'_> {
    /// Whether the session can load a tool that its preamble defers. A child
    /// cannot if its agent profile or a parent's denies `tool_search` or
    /// `call_tool` (#1328).
    #[must_use]
    pub fn loads_deferred_tools(&self) -> bool {
        self.tools
            .is_none_or(|tools| tool_search::NAMES.iter().all(|name| tools.contains(*name)))
    }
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
            tools: task.and_then(InitialTask::tools),
        })
        .map(Some)
    }
}
