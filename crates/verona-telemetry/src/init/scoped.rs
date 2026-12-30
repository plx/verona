//! Check the active filter and enforce sink restrictions (#1147, #1074).

use std::collections::HashSet;
use std::sync::{PoisonError, RwLock};

use tracing::callsite::Identifier;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata};
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::Registry;

use super::CONTENT_TARGET;

pub(super) struct ScopedFilter {
    directives: EnvFilter,
    always: RwLock<HashSet<Identifier>>,
}

impl ScopedFilter {
    pub(super) fn new(directives: EnvFilter) -> Self {
        Self {
            directives,
            always: RwLock::default(),
        }
    }

    // Keep both checks outside EnvFilter's dynamic span directives. The
    // log bridge checks the original target in enabled. File watchers can
    // log tool paths before our callback sees the event, even on a read.
    fn permits(metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        !target.starts_with(CONTENT_TARGET) && target != "notify" && !target.starts_with("notify::")
    }
}

impl Layer<Registry> for ScopedFilter {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        let interest =
            <EnvFilter as Layer<Registry>>::register_callsite(&self.directives, metadata);
        // A directive like [session]=warn must observe the INFO session
        // span to enable its WARN children. EnvFilter records this at
        // registration even when its per-event level check would say no.
        if metadata.is_span() && interest.is_always() {
            self.always
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(metadata.callsite());
        }
        // In tracing-core 0.1.36 a cold callsite can publish the first
        // dispatcher's decision after a concurrent rebuild. A cached
        // Sometimes still asks the current dispatcher in either order.
        Interest::sometimes()
    }

    fn enabled(&self, metadata: &Metadata<'_>, ctx: Context<'_, Registry>) -> bool {
        if !Self::permits(metadata) {
            return false;
        }
        self.directives.enabled(metadata, ctx)
            || (metadata.is_span()
                && self
                    .always
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains(&metadata.callsite()))
    }

    // A foreign callsite can deliver an event without consulting enabled.
    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, Registry>) -> bool {
        Self::permits(event.metadata())
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.directives.max_level_hint()
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, Registry>) {
        self.directives.on_new_span(attrs, id, ctx);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, Registry>) {
        self.directives.on_record(id, values, ctx);
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, Registry>) {
        self.directives.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, Registry>) {
        self.directives.on_exit(id, ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, Registry>) {
        self.directives.on_close(id, ctx);
    }
}
