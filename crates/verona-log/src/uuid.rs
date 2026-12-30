//! A bare UUID has no reviewed identity domain or public spelling (#1061).

use ::uuid::Uuid;

use crate::{
    Loggable, Placeholder, RenderResult, Visible,
    policy::{Fixed, Private, Rules},
};

impl Loggable for Uuid {
    type Policy = Rules<Private, Fixed>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(
            self.as_hyphenated()
                .encode_lower(&mut Self::encode_buffer()),
        )
    }
}

impl Placeholder for Uuid {
    const PLACEHOLDER: &'static str = "<uuid>";
}
