//! A dispatcher that discards what a dependency logs (#1312).

use std::sync::LazyLock;

use tracing::{
    Dispatch, Event, Metadata, Subscriber,
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
};

/// Discards every event and span.
///
/// `Dispatch::none` discards them too, but tracing doesn't know of it as a
/// subscriber. If the process has one subscriber, tracing asks only the
/// current dispatcher about a callsite that is reached for the first time,
/// and caches the answer. A callsite that is first reached in silent work
/// would then stay off everywhere. tracing asks all dispatchers that were
/// created with `Dispatch::new`, once there are two.
pub(super) struct Silent;

impl Silent {
    pub(super) fn dispatch() -> Dispatch {
        // Creating a dispatcher rebuilds the cache of every callsite, so the
        // process has only one of these.
        static DISPATCH: LazyLock<Dispatch> = LazyLock::new(|| Dispatch::new(Silent));
        DISPATCH.clone()
    }
}

impl Subscriber for Silent {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }

    // Without a hint tracing assumes TRACE for the whole process.
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::OFF)
    }

    // tracing never enters or updates a span that is not enabled, but a
    // foreign callsite can create one without asking. Any ID is valid.
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}
