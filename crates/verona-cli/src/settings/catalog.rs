//! What the CLI says about the model catalog in use (#1265).

use verona_catalog::{
    refresh::{Loaded, Source},
    snapshot::SNAPSHOT_DATE,
};
use verona_roles::resolve::SkipReason;
use verona_types::error::ErrorChain;

/// Says which catalog a new session uses, and why it is not the saved one if
/// that was passed over.
pub(crate) fn in_use(loaded: &Loaded) -> String {
    let used = match loaded.source {
        Source::Bundled => format!("the bundled model catalog of {SNAPSHOT_DATE}"),
        Source::Cached | Source::Fetched => "the saved model catalog".to_owned(),
    };
    match &loaded.passed_over {
        Some(reason) => format!(
            "{used}. Passed over the saved one: {}",
            ErrorChain::new(reason)
        ),
        None => used,
    }
}

/// What to do about a role that no provider can serve, when one of `reasons`
/// is a model that the catalog lacks. `saved` is [`Loaded::has_saved`].
pub(crate) fn refresh_advice<'a>(
    saved: bool,
    reasons: impl IntoIterator<Item = &'a SkipReason>,
) -> Option<&'static str> {
    (saved
        && reasons
            .into_iter()
            .any(|reason| matches!(reason, SkipReason::UnknownModel { .. })))
    .then_some("`verona models refresh` may add a model that the catalog lacks")
}
