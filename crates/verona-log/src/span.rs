//! Native span lifetimes and checked late projections (#1063).

mod silent;

use std::{
    fmt,
    marker::PhantomData,
    pin::Pin,
    task::{Context, Poll},
};

use tracing::{Dispatch, dispatcher, span::Id, subscriber::NoSubscriber};

use crate::emit::Field;
use silent::Silent;

/// Create a native span with checked fields and a literal name.
///
/// Use a fixed level, an optional literal `target:` and optional `parent:`
/// before the level. Omit the parent to use the current span. Use
/// `parent: None` for a root or `parent: &work` for an explicit parent.
/// The latter selects the parent's dispatcher before checking the site.
/// Use synchronous expressions for fields in that closure.
///
/// Supply initial fields as in [`event!`](crate::event). A typed field
/// like `count: u64` starts empty. Apply a modifier to the type to change
/// its policy. With any late fields the result is a pair of a [`Span`]
/// and its named [`Late`] setters. Otherwise the result is a [`Span`].
///
/// ```
/// use verona_log as vl;
/// let attempt = 1_u32;
/// let work = vl::span!(DEBUG, "retry_wait"; attempt);
/// let (child, fields) = vl::span!(parent: &work, INFO, "response";
///     count: u64, detail: sensitive!(str));
/// fields.count.record(&3);
/// fields.detail.record("diagnostic");
/// child.in_scope(|| vl::info!("finished"));
/// ```
#[macro_export]
macro_rules! span {
    ($($input:tt)*) => { $crate::__private::span! { $crate $($input)* } };
}

/// A checked span and its original dispatcher. Clones share the interval.
/// Use [`span!`](crate::span!) to create one.
pub struct Span {
    raw: tracing::Span,
    dispatch: Dispatch,
}

impl Clone for Span {
    fn clone(&self) -> Self {
        dispatcher::with_default(&self.dispatch, || wrap_span(self.raw.clone()))
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if !self.is_disabled() {
            // When closing a child, tracing-subscriber's registry releases
            // the parent via the current dispatcher. A different registry
            // may have assigned the same ID to an unrelated span.
            let raw = std::mem::replace(&mut self.raw, tracing::Span::none());
            dispatcher::with_default(&self.dispatch, || drop(raw));
        }
    }
}

impl fmt::Debug for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Span")
            .field("disabled", &self.is_disabled())
            .finish_non_exhaustive()
    }
}

impl Span {
    /// Capture this worker's current span and dispatcher. The dispatcher
    /// is retained even if there is no current span.
    #[must_use]
    pub fn current() -> Self {
        wrap_span(tracing::Span::current())
    }

    /// Keep the current dispatcher without registering or entering a span.
    #[must_use]
    pub fn none() -> Self {
        wrap_span(tracing::Span::none())
    }

    /// An empty span that discards every event and span of the work it runs,
    /// at every level and for every subscriber. Use it around a dependency
    /// that logs a value it must not, and only there: a diagnostic that would
    /// explain a failure is lost too. [`Self::in_scope`] covers the calls that
    /// the work makes on this thread and [`Self::instrument`] every poll of
    /// the future. Neither covers a task or thread that the work starts,
    /// another [`Span`] that it enters, which restores its own dispatcher, or
    /// a `log` record that goes to a plain logger.
    ///
    /// ```
    /// use verona_log::Span;
    /// let parsed = Span::silent().in_scope(|| "7".parse::<u32>());
    /// assert_eq!(parsed, Ok(7));
    /// ```
    #[must_use]
    pub fn silent() -> Self {
        Self {
            raw: tracing::Span::none(),
            dispatch: Silent::dispatch(),
        }
    }

    /// Is a subscriber installed on this worker? Check before registering
    /// the first root when a different worker uses scoped tracing (#652).
    /// This does not predict whether any specific site will be enabled.
    #[must_use]
    pub fn has_subscriber() -> bool {
        dispatcher::get_default(|d| !d.is::<NoSubscriber>() && !d.is::<Silent>())
    }

    /// Returns true for an empty span or one rejected by native filtering.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.raw.is_disabled()
    }

    /// Restore the dispatcher and enter this span for synchronous work.
    /// A disabled span still runs `work`. Use [`Self::instrument`] for futures.
    pub fn in_scope<T>(&self, work: impl FnOnce() -> T) -> T {
        dispatcher::with_default(&self.dispatch, || self.raw.in_scope(work))
    }

    /// Enter for each poll and for dropping the future, including cancellation.
    /// The result owns a clone of the span. It may move to another worker
    /// whenever `future` can.
    pub fn instrument<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        Scoped {
            span: self.clone(),
            future: Some(future),
        }
    }
}

// A dispatch installed only during poll misses cancellation on a different
// worker. Drop the pinned future in place under the same scope, without
// carrying a guard between polls or exposing an Instrumented::span getter.
pin_project_lite::pin_project! {
    struct Scoped<F> {
        span: Span,
        #[pin]
        future: Option<F>,
    }

    impl<F> PinnedDrop for Scoped<F> {
        fn drop(this: Pin<&mut Self>) {
            let mut this = this.project();
            this.span.in_scope(|| this.future.set(None));
        }
    }
}

impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        // Only the destructor removes the future.
        #[expect(
            clippy::unreachable,
            reason = "nothing can poll a value after its destructor has run"
        )]
        let Some(future) = this.future.as_pin_mut() else {
            unreachable!("polled a dropped span future")
        };
        this.span.in_scope(|| future.poll(cx))
    }
}

/// One initially empty field. The original span, key, exact input type
/// and checked projection stay bound together for the setter's lifetime.
/// Holding a setter keeps its span open.
pub struct Late<T: ?Sized> {
    owner: Span,
    key: &'static str,
    project: fn(&T) -> Field,
    // A function argument alone is contravariant. Keep lifetimes in the
    // declared type fixed even when a caller moves the setter.
    invariant: PhantomData<fn(&T) -> &T>,
}

impl<T: ?Sized> Clone for Late<T> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            key: self.key,
            project: self.project,
            invariant: PhantomData,
        }
    }
}

impl<T: ?Sized> fmt::Debug for Late<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Late")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

// An ordinary &T parameter lets Rust silently dereference a newtype
// to its public field type, bypassing the newtype's policy. Instead bind
// the actual reference target first. The blanket implementation precludes
// a caller-provided conversion.
/// Pin a late argument to its original type before any implicit dereference.
pub trait Exact {
    /// The actual referent before coercion.
    type Value: ?Sized;

    /// Borrow that same value.
    fn exact(&self) -> &Self::Value;
}

impl<T: ?Sized> Exact for T {
    type Value = T;

    fn exact(&self) -> &T {
        self
    }
}

impl<T: ?Sized> Late<T> {
    /// Project and record one value. A disabled span skips the projection.
    /// Leave the setter unused when the value is absent. Supply the exact
    /// declared type. For example, pass `s.as_str()` for a `str` field.
    pub fn record(&self, value: &(impl Exact<Value = T> + ?Sized)) {
        if !self.owner.is_disabled() {
            dispatcher::with_default(&self.owner.dispatch, || {
                let field = (self.project)(value.exact());
                #[expect(
                    clippy::disallowed_methods,
                    reason = "Late writes the projected field to its original native span"
                )]
                self.owner.raw.record(self.key, field.native());
            });
        }
    }
}

/// Finish a native callsite inside the selected dispatch.
#[must_use]
pub fn wrap_span(raw: tracing::Span) -> Span {
    Span {
        raw,
        dispatch: Dispatch::default(),
    }
}

/// Span IDs belong to one subscriber. Create an explicit child under
/// its parent's dispatcher, even after a move between worker threads.
pub fn with_parent<T>(parent: &Span, create: impl FnOnce(Option<Id>) -> T) -> T {
    dispatcher::with_default(&parent.dispatch, || create(parent.raw.id()))
}

/// Bind a setter while the macro still owns the newly created native span.
pub fn late<T: ?Sized>(
    raw: &tracing::Span,
    key: &'static str,
    project: fn(&T) -> Field,
) -> Late<T> {
    Late {
        owner: wrap_span(raw.clone()),
        key,
        project,
        invariant: PhantomData,
    }
}
