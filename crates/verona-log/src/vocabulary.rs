//! Reviewed counts, units, closed kinds and opaque names from `verona-types` (#1061).
//!
//! A count keeps its original unit. Name the unit in the field key.
//! In particular, independently report baseline and billed tokens without
//! converting between them (#773). Sizes are exact byte counts.

use verona_types::{
    BaselineTokens, BilledTokens, BlockIndex, ByteSize, Millis, ModelId, PermissionMode,
    ProviderId, ReasoningEffort, Secs, SummaryPartIndex,
};

use crate::{
    Loggable, Numeric, RenderResult, Visible,
    policy::{Private, Public, Rules},
};

// Forward each explicitly approved scalar's policy, including its sequence
// rule, and use the same primitive for numeric slots and structured fields.
macro_rules! counts {
    ($scalar:ty, $($name:ident $(<$min:ident, $max:ident>)?),+ $(,)?) => {$(
        impl $(<const $min: u64, const $max: u64>)? Loggable for $name $(<$min, $max>)? {
            type Policy = <$scalar as Loggable>::Policy;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                <$scalar as Loggable>::write_visible(&self.get(), out)
            }
        }

        impl $(<const $min: u64, const $max: u64>)? Numeric for $name $(<$min, $max>)? {
            type Primitive = $scalar;
        }
    )+};
}

counts!(u64, BaselineTokens, BilledTokens, ByteSize, Millis<MIN, MAX>, Secs<MIN, MAX>);
counts!(u32, BlockIndex, SummaryPartIndex);

// Both enums expose only fixed wire names.
impl Loggable for PermissionMode {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(self.as_str())
    }
}

impl Loggable for ReasoningEffort {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(self.as_str())
    }
}

// Both names accept arbitrary text, even when a value looks like a built-in.
impl Loggable for ProviderId {
    type Policy = Rules<Private>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.as_str().write_visible(out)
    }
}

impl Loggable for ModelId {
    type Policy = Rules<Private>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.as_str().write_visible(out)
    }
}
