//! Disclosure rules and the value-only decision table (#1055, #1057, #1058).
//!
//! An inherited request preserves both axes. A visibility change preserves the
//! replacement too, except that a bare `sensitive!` requests [`SensitiveMask`].
//! The syntax layer checks a nonblank literal before selecting [`WithReason`].
//! A reason cannot create a capability or declassify a sensitive value.
//!
//! ### Generic forwarding
//!
//! Full masking is available on a borrowed value with no extra bounds. A
//! promotion in generic code must prove that every possible argument permits it.
//!
//! ```
//! use verona_log::{Loggable, policy::{Permits, Public, Request, SensitiveMask}};
//! fn checked<T: Loggable, R>() where T::Policy: Permits<T, R> {}
//! fn disabled<T: Loggable + ?Sized>() {
//!     if false {
//!         checked::<&T, SensitiveMask>();
//!     }
//! }
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::{Loggable, policy::{Permits, Public, Request, SensitiveMask}};
//! fn checked<T: Loggable, R>() where T::Policy: Permits<T, R> {}
//! fn disabled<T: Loggable + ?Sized>() {
//!     if false {
//!         checked::<&T, Request<Public>>();
//!     }
//! }
//! ```
//!
//! ### A reason permits a private promotion in any build
//!
//! The default applies through aliases and references. A reason may justify
//! an allowed transition, but cannot expose a sensitive wrapper.
//!
//! ```
//! use verona_log::{Loggable, RenderResult, Visible, policy::{Mask, Permits, Private, Public, Request, Rules, WithReason}};
//! struct Label;
//! impl Loggable for Label {
//!     type Policy = Rules<Private>;
//!     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult { out.text("tcp") }
//! }
//! type Alias = Label;
//! fn checked<T: Loggable, R>() where T::Policy: Permits<T, R> {}
//! checked::<&Alias, Request<Public, Mask, WithReason>>();
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::{Loggable, RenderResult, Visible, policy::{Mask, Permits, Private, Public, Request, Rules, WithReason}};
//! struct Label;
//! impl Loggable for Label {
//!     type Policy = Rules<Private>;
//!     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult { out.text("tcp") }
//! }
//! type Alias = Label;
//! fn checked<T: Loggable, R>() where T::Policy: Permits<T, R> {}
//! checked::<&Alias, Request<Public, Mask>>();
//! ```
//!
//! ```
//! use verona_log::{Loggable, RenderResult, Visible, policy::{Mask, Permits, Private, Public, Request, Rules, Sensitive, WithReason}};
//! struct Account<T>(T);
//! impl<T> Loggable for Account<T> {
//!     type Policy = Rules<Private>;
//!     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult { out.text("sample") }
//! }
//! fn checked<T: Loggable>() where T::Policy: Permits<T, Request<Public, Mask, WithReason>> {}
//! checked::<Account<()>>();
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::{Loggable, RenderResult, Visible, policy::{Mask, Permits, Private, Public, Request, Rules, Sensitive, WithReason}};
//! struct Account<T>(T);
//! impl<T> Loggable for Account<T> {
//!     type Policy = Rules<Sensitive>;
//!     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult { out.text("sample") }
//! }
//! fn checked<T: Loggable>() where T::Policy: Permits<T, Request<Public, Mask, WithReason>> {}
//! checked::<Account<()>>();
//! ```
//!
//! ### Capabilities on the declaration
//!
//! Even a public value needs the capability for its hidden representation.
//!
//! ```
//! use verona_log::{Loggable, RenderResult, Visible, policy::{Fixed, Mask, Public, Rules}};
//! struct Status;
//! impl Loggable for Status {
//!     type Policy = Rules<Public, Mask>;
//!     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult { out.text("ok") }
//! }
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::{Loggable, RenderResult, Visible, policy::{Fixed, Mask, Public, Rules}};
//! struct Status;
//! impl Loggable for Status {
//!     type Policy = Rules<Public, Fixed>;
//!     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult { out.text("ok") }
//! }
//! ```

pub(crate) mod transparent;

use std::marker::PhantomData;

use crate::{Context, CorrelationInput, Loggable, Placeholder, correlation::Access};

pub(crate) fn replacement<T: Loggable + ?Sized, R>() -> &'static str
where
    T::Policy: Permits<T, R>,
{
    <T::Policy as sealed::Proof<T, R>>::HIDDEN
}

pub(crate) fn tag<T: Loggable + ?Sized, R>(context: &Context, value: &T) -> Option<String>
where
    T::Policy: Permits<T, R>,
{
    let domain = <T::Policy as sealed::Proof<T, R>>::DOMAIN?;
    correlate::<T, R>(&context.key()?.access(domain)?, value)
}

fn correlate<T: Loggable + ?Sized, R>(access: &Access<'_>, value: &T) -> Option<String>
where
    T::Policy: Permits<T, R>,
{
    <T::Policy as sealed::Proof<T, R>>::correlate(access, value)
}

/// A declaration. The type must provide any capabilities it selects.
/// The last parameter selects public structure or a sensitive mask for a
/// sequence of these elements, independently of a single element's visibility.
#[derive(Debug)]
pub struct Rules<V, S = Mask, B = Public>(PhantomData<(V, S, B)>);

/// A type-level request for visibility `V` and strategy `S`, with reason state `R`.
///
/// The markers contain no reason string and cannot carry a value to a sink.
#[derive(Debug)]
pub struct Request<V = Keep, S = Keep, R = NoReason>(PhantomData<(V, S, R)>);

/// Leave an axis unchanged.
#[derive(Debug)]
pub enum Keep {}
/// No explanatory literal was supplied.
#[derive(Debug)]
pub enum NoReason {}
/// The syntax layer checked a reason literal.
#[derive(Debug)]
pub enum WithReason {}

/// Use both declared defaults.
pub type Inherit = Request;
/// Hide the entire value without calling any of its hooks.
pub type SensitiveMask = Request<Sensitive, Mask>;

/// Proof that this type can use its defaults and can always be fully masked.
pub trait Policy<T: ?Sized>: Permits<T, Inherit> + Permits<T, SensitiveMask> {
    /// The declaration for a homogeneous container of these values.
    type Sequence<C: ?Sized>: Policy<C>;
}

impl<T: ?Sized, P: Permits<T, Inherit> + Permits<T, SensitiveMask>> Policy<T> for P {
    type Sequence<C: ?Sized> = <P as sealed::Proof<T, Inherit>>::ForSequence<C>;
}

/// A legal transition for one value type, including the selected capabilities.
///
/// This relation is sealed for the entire tuple. Callers may put a bound on
/// a generic function but cannot add exceptions for their own types.
///
/// A proof cannot bypass visibility checks to request a tag directly.
///
/// ```
/// use verona_log::{Context, Loggable, policy::Permits};
/// fn check<T: Loggable<Policy = P>, R, P: Permits<T, R>>(ctx: &Context, value: &T) -> String {
///     verona_log::render(ctx, value)
/// }
/// ```
///
/// ```compile_fail,E0308
/// use verona_log::{Context, Loggable, policy::Permits};
/// fn check<T: Loggable<Policy = P>, R, P: Permits<T, R>>(ctx: &Context, value: &T) -> String {
///     P::correlate(ctx, value).unwrap()
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "logging policy `{Self}` does not permit `{R}` for `{T}`",
    note = "inherit the policy or mask the value. Promotions require a nonblank literal reason and a supported strategy. Sensitive values stay hidden"
)]
pub trait Permits<T: ?Sized, R>: sealed::Proof<T, R> {
    /// The resulting policy for a transparent wrapper.
    type Applied: transparent::Axes;
    /// The two approved axes, independent of the current build and log level.
    const CLASS: Classification;
}

#[diagnostic::do_not_recommend]
impl<T: ?Sized, R, P: sealed::Proof<T, R>> Permits<T, R> for P {
    type Applied = P::Output;
    const CLASS: Classification = P::APPROVED;
}

/// The two independent axes of a declaration or request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Classification {
    /// Whether an approved representation may be visible.
    pub visibility: Visibility,
    /// What to show when hidden, even if this strategy is currently latent.
    pub strategy: Strategy,
}

/// Informative replacements explicitly supported by a type.
#[derive(Clone, Copy, Debug, Default)]
pub struct Capabilities {
    /// Implements [`Placeholder`].
    pub placeholder: bool,
    /// Implements [`CorrelationInput`].
    pub correlation: bool,
}

/// The effect of an approved policy. Contains no input or projected value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Allow the approved writer.
    Visible,
    /// Use only the selected replacement.
    Hidden(Strategy),
}

impl Classification {
    /// Evaluate the rules on metadata alone. No value can be rendered through
    /// this API. Both the declaration and the request must be supported.
    ///
    /// Returns `None` for a denied transition, including an invalid declaration.
    #[must_use]
    pub fn resolve(
        self,
        requested: Self,
        capabilities: Capabilities,
        reason: bool,
        development: bool,
    ) -> Option<Decision> {
        (capabilities.supports(self.strategy)
            && capabilities.supports(requested.strategy)
            && self.visibility.permits(requested.visibility, reason)
            && self.strategy.permits(requested.strategy, reason))
        .then(|| requested.decision(development))
    }

    pub(crate) fn decision(self, development: bool) -> Decision {
        let visible = match self.visibility {
            Visibility::Public => true,
            Visibility::Private => development,
            Visibility::Sensitive => false,
        };
        if visible {
            Decision::Visible
        } else {
            Decision::Hidden(self.strategy)
        }
    }
}

impl Capabilities {
    fn supports(self, strategy: Strategy) -> bool {
        match strategy {
            Strategy::Mask => true,
            Strategy::Fixed => self.placeholder,
            Strategy::Correlate => self.correlation,
        }
    }
}

// Each row emits both the trait proofs and the pure decision table. The
// lists specify free, reasoned and forbidden transitions in order. The
// capability check is independent of this table.
macro_rules! axis {
    ($(#[$doc:meta])* $name:ident, $tag:ident {
        $($(#[$help:meta])* $from:ident => [$($free:ident),*] [$($why:ident),*] [$($deny:ident),*];)*
    }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[$help])* $from,)*
        }

        $(
            $(#[$help])*
            #[derive(Debug)]
            pub enum $from {}
            impl sealed::$tag for $from {
                const VALUE: $name = $name::$from;
            }
            $(impl<W> sealed::Change<$free, W> for $from {
                type End = $free;
            })*
            $(impl sealed::Change<$why, WithReason> for $from {
                type End = $why;
            })*
        )*

        impl $name {
            fn permits(self, to: Self, reason: bool) -> bool {
                match (self, to) {
                    $($((Self::$from, Self::$free) => true,)*
                      $((Self::$from, Self::$why) => reason,)*
                      $((Self::$from, Self::$deny) => false,)*)*
                }
            }
        }
    };
}

axis! {
    /// When a value may reveal its approved representation.
    Visibility, Level {
        /// Visible in every build.
        Public => [Public, Private, Sensitive] [] [];
        /// Hidden unless a development context explicitly permits disclosure.
        Private => [Private, Sensitive] [Public] [];
        /// Always hidden, even in a revealing development process.
        Sensitive => [Sensitive] [] [Public, Private];
    }
}

axis! {
    /// What replaces a hidden value.
    Strategy, Fallback {
        /// One fixed redaction marker.
        Mask => [Mask] [Fixed, Correlate] [];
        /// The type's constant placeholder.
        Fixed => [Mask, Fixed] [Correlate] [];
        /// A tag scoped to this execution and semantic domain.
        Correlate => [Mask, Correlate] [Fixed] [];
    }
}

/// Forward the exact request to the referent. Only reviewed wrappers
/// can select this policy.
#[derive(Debug)]
pub enum Forward {}

/// Only an original policy or a reviewed standard wrapper can have
/// an encoder of its own. Transparent wrappers inherit the source's
/// capabilities until the declaration explicitly introduces a new one.
#[diagnostic::on_unimplemented(
    message = "this transparent policy inherits its encoder",
    note = "a new encoder requires a reviewed correlate declaration over a public or private source"
)]
pub trait EncodingPolicy {}
impl<V, S, B> EncodingPolicy for Rules<V, S, B> {}
impl EncodingPolicy for Forward {}

/// A forwarded constant must come from its original implementation.
#[diagnostic::on_unimplemented(
    message = "this transparent policy inherits its placeholder",
    note = "declare a new placeholder strategy on the wrapper before implementing Placeholder"
)]
pub trait PlaceholderPolicy {}
impl<V, S, B> PlaceholderPolicy for Rules<V, S, B> {}
impl PlaceholderPolicy for Forward {}

mod sealed {
    use verona_types::secret::REDACTED;

    use super::{
        Access, Classification, Correlate, CorrelationInput, Fixed, Forward, Keep, Loggable, Mask,
        NoReason, Permits, Placeholder, Policy, Public, Request, Rules, Sensitive, Strategy,
        Visibility, WithReason,
    };

    #[expect(
        unnameable_types,
        reason = "seal permissions, including the value and request"
    )]
    pub trait Proof<T: ?Sized, R> {
        type Output: super::transparent::Axes;
        type ForSequence<C: ?Sized>: Policy<C>;
        const APPROVED: Classification;
        const HIDDEN: &'static str;
        const DOMAIN: Option<&'static str>;

        fn correlate(access: &Access<'_>, value: &T) -> Option<String>
        where
            T: Loggable<Policy = Self>;
    }

    #[expect(
        unnameable_types,
        reason = "keep the transition table closed to downstream impls"
    )]
    pub trait Change<To, W> {
        type End;
    }
    impl<From, W> Change<Keep, W> for From {
        type End = From;
    }

    /// Every visibility level can always be restricted to sensitive.
    pub trait Level: Change<Sensitive, NoReason, End = Sensitive> {
        /// Visibility selected by this marker.
        const VALUE: Visibility;
    }
    /// Every replacement can always be restricted to a full mask.
    pub trait Fallback: Change<Mask, NoReason, End = Mask> {
        /// Replacement selected by this marker.
        const VALUE: Strategy;
    }
    pub(super) trait Reason {}
    impl Reason for NoReason {}
    impl Reason for WithReason {}

    trait Available<T: ?Sized> {
        const HIDDEN: &'static str;
        const DOMAIN: Option<&'static str> = None;

        fn correlate(_: &Access<'_>, _: &T) -> Option<String> {
            None
        }
    }
    impl<T: ?Sized> Available<T> for Mask {
        const HIDDEN: &'static str = REDACTED;
    }
    impl<T: Placeholder + ?Sized> Available<T> for Fixed {
        const HIDDEN: &'static str = T::PLACEHOLDER;
    }
    impl<T: CorrelationInput + ?Sized> Available<T> for Correlate {
        // Check the key and domain before following even the first wrapper.
        const HIDDEN: &'static str = REDACTED;
        const DOMAIN: Option<&'static str> = Some(T::DOMAIN);

        fn correlate(access: &Access<'_>, value: &T) -> Option<String> {
            access.tag(value)
        }
    }

    // A sensitive sequence remains opaque through further sequence nesting.
    trait Buffer: Level + Change<Sensitive, NoReason, End = Sensitive> {}
    impl Buffer for Public {}
    impl Buffer for Sensitive {}

    impl<T: ?Sized, V, S, B: Buffer, ToV, ToS, W, FinalV, FinalS> Proof<T, Request<ToV, ToS, W>>
        for Rules<V, S, B>
    where
        V: Level + Change<ToV, W, End = FinalV>,
        S: Fallback + Change<ToS, W, End = FinalS> + Available<T>,
        FinalV: Level,
        FinalS: Fallback + Available<T>,
        W: Reason,
    {
        type Output = Rules<FinalV, FinalS, B>;
        type ForSequence<C: ?Sized> = Rules<B, Mask, B>;
        const HIDDEN: &'static str = <FinalS as Available<T>>::HIDDEN;
        const DOMAIN: Option<&'static str> = <FinalS as Available<T>>::DOMAIN;
        const APPROVED: Classification = Classification {
            visibility: FinalV::VALUE,
            strategy: FinalS::VALUE,
        };

        fn correlate(access: &Access<'_>, value: &T) -> Option<String> {
            <FinalS as Available<T>>::correlate(access, value)
        }
    }

    macro_rules! forward {
        ($ty:ty, [$($bounds:tt)*], $value:ident => $inner:expr) => {
            impl<T: Loggable $($bounds)*, R> Proof<$ty, R> for Forward
            where
                T::Policy: Permits<T, R>,
            {
                type Output = <T::Policy as Permits<T, R>>::Applied;
                type ForSequence<C: ?Sized> = <T::Policy as Policy<T>>::Sequence<C>;
                const HIDDEN: &'static str = <T::Policy as Proof<T, R>>::HIDDEN;
                const DOMAIN: Option<&'static str> = <T::Policy as Proof<T, R>>::DOMAIN;
                const APPROVED: Classification = <T::Policy as Permits<T, R>>::CLASS;

                fn correlate(access: &Access<'_>, $value: &$ty) -> Option<String> {
                    super::correlate::<T, R>(access, $inner)
                }
            }
        };
    }

    crate::standard::forwarding!(forward);
}
