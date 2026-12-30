//! Approved standard library values and transparent wrappers (#1058).
//!
//! A `Debug` implementation alone grants no permission.
//!
//! ```
//! use verona_log::Loggable;
//! #[derive(Debug)]
//! struct Diagnostic;
//! fn approved<T: Loggable>() {}
//! approved::<String>();
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::Loggable;
//! #[derive(Debug)]
//! struct Diagnostic;
//! fn approved<T: Loggable>() {}
//! approved::<Diagnostic>();
//! ```
//!
//! Containers require opt-in for every element, including empty inputs.
//!
//! ```
//! use verona_log::{Context, render};
//! let text = render(&Context::strict(), &Vec::<u32>::new());
//! assert!(!text.is_empty());
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::{Context, render};
//! let text = render(&Context::strict(), &Vec::<verona_types::secret::Secret>::new());
//! assert!(!text.is_empty());
//! ```
//!
//! A reason cannot promote a byte buffer, even through wrappers.
//!
//! ```
//! use verona_log::{Loggable, policy::{Mask, Permits, Public, Request, WithReason}};
//! fn approved<T: Loggable>() where T::Policy: Permits<T, Request<Public, Mask, WithReason>> {}
//! approved::<Vec<Box<u32>>>();
//! ```
//!
//! ```compile_fail,E0277
//! use verona_log::{Loggable, policy::{Mask, Permits, Public, Request, WithReason}};
//! fn approved<T: Loggable>() where T::Policy: Permits<T, Request<Public, Mask, WithReason>> {}
//! approved::<Vec<Box<u8>>>();
//! ```

mod collections;

use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    num::NonZero,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    CorrelationInput, CorrelationWriter, Loggable, Numeric, Placeholder, RenderResult, Visible,
    policy::{Forward, Private, Public, Rules},
    render::TEXT_BYTES,
};

// Both visible and hidden paths forward through this exact list. In
// particular, Cow always uses its borrowed form, even for owned storage.
macro_rules! forwarding {
    ($apply:ident) => {
        $apply!(&T, [+ ?Sized], value => value);
        $apply!(&mut T, [+ ?Sized], value => value);
        $apply!(Box<T>, [+ ?Sized], value => value);
        $apply!(std::rc::Rc<T>, [+ ?Sized], value => value);
        $apply!(std::sync::Arc<T>, [+ ?Sized], value => value);
        $apply!(std::borrow::Cow<'_, T>, [+ ToOwned + ?Sized], value => value);
        $apply!(std::cmp::Reverse<T>, [], value => &value.0);
        $apply!(std::num::Wrapping<T>, [], value => &value.0);
        $apply!(std::num::Saturating<T>, [], value => &value.0);
    };
}
pub(crate) use forwarding;

macro_rules! reference {
    ($ty:ty, [$($bounds:tt)*], $value:ident => $inner:expr) => {
        impl<T: Loggable $($bounds)*> Loggable for $ty {
            type Policy = Forward;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                let $value = self;
                T::write_visible($inner, out)
            }
        }

        impl<T: Placeholder $($bounds)*> Placeholder for $ty {
            const PLACEHOLDER: &'static str = T::PLACEHOLDER;
        }

        impl<T: Numeric $($bounds)*> Numeric for $ty {
            type Primitive = T::Primitive;
        }

        impl<T: CorrelationInput $($bounds)*> CorrelationInput for $ty {
            const DOMAIN: &'static str = T::DOMAIN;

            fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
                let $value = self;
                T::encode($inner, input)
            }
        }
    };
}
forwarding!(reference);

macro_rules! nonzero {
    ($($ty:ty),+) => {
        $(
            impl Loggable for NonZero<$ty> {
                type Policy = <$ty as Loggable>::Policy;

                fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                    self.get().write_visible(out)
                }
            }
            impl Numeric for NonZero<$ty> {
                type Primitive = $ty;
            }
        )+
    };
}
nonzero!(
    i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
);

// Decode at most one byte beyond the budget. Lossy UTF-8 never shortens
// the input, so the writer will signal any truncation and trim to a whole
// character. Never allocate a copy of a large invalid OS or C string.
fn encoded(out: &mut Visible<'_>, bytes: &[u8]) -> RenderResult {
    let prefix = &bytes[..bytes.len().min(TEXT_BYTES + 1)];
    out.string(&String::from_utf8_lossy(prefix))
}

macro_rules! private_bytes {
    ($($ty:ty, $value:ident => $bytes:expr);+ $(;)?) => {
        $(
            impl Loggable for $ty {
                type Policy = Rules<Private>;

                fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                    let $value = self;
                    encoded(out, $bytes)
                }
            }
        )+
    };
}
private_bytes! {
    CStr, value => value.to_bytes();
    CString, value => value.as_bytes();
    OsStr, value => value.as_encoded_bytes();
    OsString, value => value.as_encoded_bytes();
    Path, value => value.as_os_str().as_encoded_bytes();
    PathBuf, value => value.as_os_str().as_encoded_bytes();
}

// The standard numeric address format is bounded and performs no lookup.
macro_rules! addresses {
    ($($ty:ty),+) => {
        $(
            impl Loggable for $ty {
                type Policy = Rules<Private>;

                fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                    out.string(&self.to_string())
                }
            }
        )+
    };
}
addresses!(
    IpAddr,
    Ipv4Addr,
    Ipv6Addr,
    SocketAddr,
    SocketAddrV4,
    SocketAddrV6
);

impl Loggable for Duration {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.as_nanos().write_visible(out)
    }
}

impl Loggable for SystemTime {
    type Policy = Rules<Private>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        let (sign, duration) = match self.duration_since(UNIX_EPOCH) {
            Ok(after) => (1_i128, after),
            Err(before) => (-1_i128, before.duration()),
        };
        // All standard durations fit. Refuse the value if that ever changes.
        #[expect(clippy::map_err_ignore, reason = "fmt::Error cannot hold a cause")]
        let nanos = i128::try_from(duration.as_nanos()).map_err(|_| fmt::Error)?;
        (sign * nanos).write_visible(out)
    }
}

impl Loggable for io::ErrorKind {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(&self.to_string())
    }
}

impl Loggable for io::Error {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.child(&self.kind())?;
        if let Some(code) = self.raw_os_error() {
            out.text(" (os error ")?;
            out.child(&code)?;
            out.text(")")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        borrow::Cow,
        num::{NonZeroI8, NonZeroU128, Saturating, Wrapping},
    };

    use crate::{
        Context,
        policy::Inherit,
        render::{Projected, project},
        scalar::Scalar,
    };

    #[test]
    fn wrappers_keep_the_approved_native_scalar() {
        let ctx = Context::strict();
        assert!(matches!(
            project::<_, Inherit>(&ctx, &Saturating(NonZeroI8::MIN)),
            Projected::Scalar(Scalar::I8(i8::MIN))
        ));
        assert!(matches!(
            project::<_, Inherit>(&ctx, &Box::new(Wrapping(NonZeroU128::MAX))),
            Projected::Scalar(Scalar::U128(u128::MAX))
        ));
        let number = Cow::Borrowed(&1.2_f32);
        assert!(matches!(
            project::<_, Inherit>(&ctx, &number),
            Projected::Scalar(Scalar::F32(value)) if value.to_bits() == 1.2_f32.to_bits()
        ));
    }
}
