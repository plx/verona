//! Public model IDs for local traces under the `model-ids` feature (#1061).
//!
//! These five IDs join resumed sessions and link local spans to exported
//! traces. They remain linkable across runs and can reveal creation time.
//! Review any addition individually, including other generated IDs.

use verona_model::id;

use crate::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};

macro_rules! trace_ids {
    ($($name:ident),+ $(,)?) => {$(
        impl Loggable for id::$name {
            type Policy = Rules<Public>;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                // The model owns this fixed-width prefix and UUID spelling.
                out.text(&self.to_string())
            }
        }
    )+};
}

trace_ids!(SessionId, AttemptId, ScopeId, InvocationId, OperationId);
