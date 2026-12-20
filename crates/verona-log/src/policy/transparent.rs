//! Check a newtype declaration once, then apply subsequent requests to
//! the resulting classification. Preserve the source's sequence rule (#1060).

use std::marker::PhantomData;

use super::{
    Access, Classification, Correlate, Fixed, Inherit, Keep, Loggable, Mask, NoReason, Permits,
    Placeholder, PlaceholderPolicy, Policy, Private, Request, Rules, Sensitive, SensitiveMask,
    WithReason, correlate,
    sealed::{Change, Proof, Reason},
};

/// Only this module can authorize a borrow for an inherited tag. The
/// invariant parameter prevents borrowing a different wrapper with it.
#[derive(Debug)]
pub struct AccessToken<W: ?Sized>(PhantomData<fn(&W) -> &W>);

/// A derive provides exactly the field it uses on the visible path.
pub trait Inner<I: ?Sized> {
    /// Lend the field only to the policy selected by this wrapper.
    fn inner(&self, access: AccessToken<Self>) -> &I;
}

/// A transparent wrapper that keeps the inner replacement capabilities.
#[derive(Debug)]
pub struct Through<I: ?Sized, D = ()>(PhantomData<fn(&I) -> D>);

// Do not require any particular form of the inner policy here. In
// particular, W<T> must accept every T: Loggable without further bounds.
impl<W: Inner<I> + ?Sized, I: Loggable + ?Sized, R> Proof<W, R> for Through<I>
where
    I::Policy: Permits<I, R>,
{
    type Output = <I::Policy as Permits<I, R>>::Applied;
    type ForSequence<C: ?Sized> = <I::Policy as Policy<I>>::Sequence<C>;
    const APPROVED: Classification = <I::Policy as Permits<I, R>>::CLASS;
    const HIDDEN: &'static str = <I::Policy as Proof<I, R>>::HIDDEN;
    const DOMAIN: Option<&'static str> = <I::Policy as Proof<I, R>>::DOMAIN;

    fn correlate(access: &Access<'_>, value: &W) -> Option<String> {
        correlate::<I, R>(access, value.inner(AccessToken(PhantomData)))
    }
}

pub use super::sealed::{Fallback, Level};

/// The approved result always has two independently checked axes and a
/// buffer rule. Preserve those guarantees for an abstract policy too.
pub trait Axes {
    /// Visibility after the request.
    type Visibility: Level;
    /// Replacement after the request.
    type Strategy: Fallback;
    /// Visibility of a homogeneous sequence.
    type Buffer;
}

impl<V: Level, S: Fallback, B> Axes for Rules<V, S, B> {
    type Visibility = V;
    type Strategy = S;
    type Buffer = B;
}

/// A request to keep the declaration needs precisely the declaration's
/// own proof. A request for a full mask always follows `SensitiveMask`.
/// Only an explicit informative strategy needs another capability proof.
pub trait Replacement<D> {
    /// Check this request against the source after checking the wrapper.
    type Request;
    /// When the wrapper supplies its own constant, only a correlation
    /// request needs anything beyond the inner full mask.
    type WithConstant;
}
impl<D> Replacement<D> for Keep {
    type Request = D;
    type WithConstant = SensitiveMask;
}
impl<D> Replacement<D> for Mask {
    type Request = SensitiveMask;
    type WithConstant = SensitiveMask;
}
impl<D> Replacement<D> for Fixed {
    type Request = Request<Sensitive, Fixed, WithReason>;
    type WithConstant = SensitiveMask;
}
impl<D> Replacement<D> for Correlate {
    type Request = Request<Sensitive, Correlate, WithReason>;
    type WithConstant = Self::Request;
}

// Check the declaration against the original policy, then check both
// axes against that declaration. The source supplies only the resulting
// replacement. Never reapply its visibility.
impl<W, I, DV, DS, DR, A, V, S, ToV, ToS, R, Source> Proof<W, Request<ToV, ToS, R>>
    for Through<I, Request<DV, DS, DR>>
where
    W: Inner<I> + ?Sized,
    I: Loggable + ?Sized,
    I::Policy: Permits<I, Request<DV, DS, DR>, Applied = A> + Permits<I, Source>,
    A: Axes<Visibility = V, Strategy = S>,
    V: Change<ToV, R>,
    S: Change<ToS, R>,
    V::End: Level,
    S::End: Fallback,
    ToS: Replacement<Request<DV, DS, DR>, Request = Source>,
    R: Reason,
{
    type Output = Rules<V::End, S::End, A::Buffer>;
    type ForSequence<C: ?Sized> = <I::Policy as Policy<I>>::Sequence<C>;
    const APPROVED: Classification = Classification {
        visibility: V::End::VALUE,
        strategy: S::End::VALUE,
    };
    const HIDDEN: &'static str = <I::Policy as Proof<I, Source>>::HIDDEN;
    const DOMAIN: Option<&'static str> = <I::Policy as Proof<I, Source>>::DOMAIN;

    fn correlate(access: &Access<'_>, value: &W) -> Option<String> {
        correlate::<I, Source>(access, value.inner(AccessToken(PhantomData)))
    }
}

/// Resolve an explicit informative replacement against the original
/// declaration, including a strategy that is latent on a public value.
pub type Declared<I, D> =
    <<<I as Loggable>::Policy as Permits<I, Inherit>>::Applied as NewStrategy<I, D>>::Policy;

/// A checked strategy declaration on normalized source rules.
#[diagnostic::on_unimplemented(
    message = "cannot introduce this logging strategy over `{Self}`",
    note = "sensitive values cannot acquire a new encoder. Explain an informative change with a literal reason"
)]
pub trait NewStrategy<I: ?Sized, D> {
    /// The declaration against which later requests will be checked.
    type Policy;
}

// Repeating a strategy must keep the original capability and domain.
// Choosing an existing sensitive encoder also only forwards it.
#[diagnostic::do_not_recommend]
impl<I: ?Sized, V, S, B, ToV, R> NewStrategy<I, Request<ToV, S, R>> for Rules<V, S, B> {
    type Policy = Through<I, Request<ToV, S, R>>;
}

// The ordinary transition table decides whether a change is permitted.
// A public or private source permits the domain type to supply its own
// reviewed capability. A sensitive source permits only a new constant.
macro_rules! replace {
    ($old:ty => $new:ty, sensitive: $restricted:ty $(, require $requires:ty)?) => {
        #[diagnostic::do_not_recommend]
        impl<I: ?Sized, V, B, ToV, R> NewStrategy<I, Request<ToV, $new, R>> for Rules<V, $old, B>
        where
            V: Change<Private, NoReason> + Change<ToV, R>,
            $old: Change<$new, R>,
            R: Reason,
        {
            type Policy = Rules<<V as Change<ToV, R>>::End, $new, B>;
        }

        #[diagnostic::do_not_recommend]
        impl<I: ?Sized, B, ToV, R> NewStrategy<I, Request<ToV, $new, R>>
            for Rules<Sensitive, $old, B>
        where
            Sensitive: Change<ToV, R>,
            I: Loggable,
            $(I::Policy: Permits<I, $requires>,)?
            $old: Change<$new, R>,
            R: Reason,
        {
            type Policy = $restricted;
        }
    };
}

replace!(Mask => Fixed, sensitive: Through<I, Fixed>);
replace!(Correlate => Fixed, sensitive: Through<I, Fixed>);
replace!(Mask => Correlate, sensitive: Through<I, Request<ToV, Correlate, R>>,
    require Request<ToV, Correlate, R>);
replace!(Fixed => Correlate, sensitive: Through<I, Request<ToV, Correlate, R>>,
    require Request<ToV, Correlate, R>);

// A new constant cannot read the value. Preserve any existing ability to
// request a tag, but never allow a new encoder to observe this source.
impl<I: ?Sized> PlaceholderPolicy for Through<I, Fixed> {}

impl<W, I, ToV, ToS, R, End, Source> Proof<W, Request<ToV, ToS, R>> for Through<I, Fixed>
where
    W: Placeholder + Inner<I> + ?Sized,
    I: Loggable + ?Sized,
    Sensitive: Change<ToV, R>,
    Fixed: Change<ToS, R, End = End>,
    End: Fallback,
    R: Reason,
    ToS: Replacement<Fixed, WithConstant = Source>,
    I::Policy: Permits<I, Source>,
{
    type Output =
        Rules<Sensitive, End, <<I::Policy as Permits<I, Inherit>>::Applied as Axes>::Buffer>;
    type ForSequence<C: ?Sized> = <I::Policy as Policy<I>>::Sequence<C>;
    const APPROVED: Classification = Classification {
        visibility: super::Visibility::Sensitive,
        strategy: End::VALUE,
    };
    const HIDDEN: &'static str = match End::VALUE {
        super::Strategy::Fixed => W::PLACEHOLDER,
        super::Strategy::Mask | super::Strategy::Correlate => verona_types::secret::REDACTED,
    };
    const DOMAIN: Option<&'static str> = <I::Policy as Proof<I, Source>>::DOMAIN;

    fn correlate(access: &Access<'_>, value: &W) -> Option<String> {
        correlate::<I, Source>(access, value.inner(AccessToken(PhantomData)))
    }
}
