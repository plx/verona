//! Keep the edit tools as they were while a request replays reasoning (#1217).
//!
//! `[editing]` can give two model families different edit tools. The epoch's
//! preamble holds the tools of every [`EditStyle`], and each request offers
//! one style. Some providers bind reasoning to the `tools` sent before it
//! (spec 4.5), so the choice follows the rule that
//! [`web_search`](super::web_search) describes:
//!
//! - A request that replays bound content keeps the style that the content
//!   was produced under, even after a switch to a model that would get the
//!   other one. Both styles always work, so nothing has to be withdrawn.
//! - A request with no bound content to replay takes the style that the
//!   policy selects for its model.
//! - Sessions from before this rule can hold bound content from both styles
//!   in one epoch. No request can replay both, so it starts a new epoch.

use verona_model::invocation::InvocationInput;
use verona_tools_patch::selection::EditStyle;

use crate::controls::read_object;
use crate::r#loop::{AgentLoop, LoopError};
use crate::prepare::{BuiltRequest, FrozenModelConfig};

impl AgentLoop {
    /// Chooses the edit tools that `built` offers. Returns whether each
    /// invocation in `replayed` had the same ones.
    pub(super) fn select_edit_tools(
        &self,
        built: &mut BuiltRequest,
        replayed: &[&InvocationInput],
    ) -> Result<bool, LoopError> {
        if built.edit_style.is_none() {
            return Ok(true);
        }
        let mut earlier = None;
        for input in replayed {
            let Some(style) = self.sent_edit_style(input)? else {
                continue;
            };
            if *earlier.get_or_insert(style) != style {
                return Ok(false);
            }
        }
        if let Some(style) = earlier
            && built.edit_style != Some(style)
        {
            self.setup.preamble.offer_edit_tools(built, style);
        }
        Ok(true)
    }

    fn sent_edit_style(&self, input: &InvocationInput) -> Result<Option<EditStyle>, LoopError> {
        self.edit_styles.get_or_read(input.invocation_id, || {
            let sent: FrozenModelConfig = read_object(&self.session, input.model_config_ref)?;
            Ok(sent.edit_style)
        })
    }
}
