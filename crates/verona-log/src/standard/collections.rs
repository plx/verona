//! Structural values and opaque buffer handling (#1058).

use std::{
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque},
    ops::{self, Bound, RangeBounds},
    range,
};

use crate::{
    Loggable, RenderResult, Visible,
    policy::{Policy, Public, Rules},
};

fn variant<T: Loggable>(out: &mut Visible<'_>, label: &str, value: &T) -> RenderResult {
    out.delimited(label, ")", |out| out.child(value))
}

impl<T: Loggable> Loggable for Option<T> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        match self {
            Some(value) => variant(out, "Some(", value),
            None => out.text("None"),
        }
    }
}

impl<T: Loggable, E: Loggable> Loggable for Result<T, E> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        match self {
            Ok(value) => variant(out, "Ok(", value),
            Err(error) => variant(out, "Err(", error),
        }
    }
}

impl<T: Loggable> Loggable for Bound<T> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        match self {
            Bound::Included(value) => variant(out, "Included(", value),
            Bound::Excluded(value) => variant(out, "Excluded(", value),
            Bound::Unbounded => out.text("Unbounded"),
        }
    }
}

// Inspect the bounds without advancing the range or comparing its elements.
fn bounds<T: Loggable>(out: &mut Visible<'_>, value: &impl RangeBounds<T>) -> RenderResult {
    if let Bound::Included(start) = value.start_bound() {
        out.child(start)?;
    }
    match value.end_bound() {
        Bound::Included(end) => {
            out.text("..=")?;
            out.child(end)
        }
        Bound::Excluded(end) => {
            out.text("..")?;
            out.child(end)
        }
        Bound::Unbounded => out.text(".."),
    }
}

macro_rules! ranges {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl<T: Loggable> Loggable for $ty {
                type Policy = Rules<Public>;

                fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                    bounds::<T>(out, self)
                }
            }
        )+
    };
}
ranges! {
    ops::Range<T>, ops::RangeInclusive<T>, ops::RangeFrom<T>,
    ops::RangeTo<T>, ops::RangeToInclusive<T>, range::Range<T>,
    range::RangeInclusive<T>, range::RangeFrom<T>, range::RangeToInclusive<T>,
}

impl Loggable for ops::RangeFull {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text("..")
    }
}

macro_rules! tuples {
    ($first:ident $head:ident, $($ty:ident $field:ident),+) => {
        impl<$first: Loggable, $($ty: Loggable),+> Loggable for ($first, $($ty,)+) {
            type Policy = Rules<Public>;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                let ($head, $($field,)+) = self;
                out.delimited("(", ")", |out| {
                    out.child($head)?;
                    $(
                        out.text(", ")?;
                        out.child($field)?;
                    )+
                    Ok(())
                })
            }
        }
        tuples!($($ty $field),+);
    };
    ($ty:ident $field:ident) => {
        impl<$ty: Loggable> Loggable for ($ty,) {
            type Policy = Rules<Public>;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                out.delimited("(", ",)", |out| out.child(&self.0))
            }
        }
    };
}
tuples!(A a0, B a1, C a2, D a3, E a4, F a5, G a6, H a7, I a8, J a9, K a10, L a11);

// The proof selects one policy for the whole sequence, even if empty.
// Arrays and slices must make the same choice when borrowed.
type Sequence<T, C> = <<T as Loggable>::Policy as Policy<T>>::Sequence<C>;

macro_rules! sequences {
    ($($ty:ty $(; $extra:ident : $kind:ty)?),+ $(,)?) => {
        $(
            impl<T: Loggable $(, const $extra: $kind)?> Loggable for $ty {
                type Policy = Sequence<T, Self>;

                fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                    out.entries(self.iter())
                }
            }
        )+
    };
}
sequences! {
    [T], [T; N]; N: usize, Vec<T>, VecDeque<T>, LinkedList<T>, BinaryHeap<T>, BTreeSet<T>,
}

impl<K: Loggable, V: Loggable> Loggable for BTreeMap<K, V> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        // A pair is one entry. Distinct private keys can have identical projections.
        out.entries(self.iter())
    }
}

// Even the first item of a sparse hash table can require scanning empty
// buckets. The capacity check helps with preallocated tables but does not
// bound the underlying scan after deletions. See the crate coverage table.
const MAX_HASH_CAPACITY: usize = 1024;

impl<T: Loggable, S> Loggable for HashSet<T, S> {
    type Policy = Sequence<T, Self>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        if self.capacity() > MAX_HASH_CAPACITY {
            return out.text("[…]");
        }
        out.entries(self.iter())
    }
}

impl<K: Loggable, V: Loggable, S> Loggable for HashMap<K, V, S> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        if self.capacity() > MAX_HASH_CAPACITY {
            return out.text("[…]");
        }
        out.entries(self.iter())
    }
}
