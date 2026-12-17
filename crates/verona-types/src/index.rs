//! [`BlockIndex`], the position of a content block in a model's streamed
//! output, and [`SummaryPartIndex`], the position of a summary part in a
//! reasoning block.
//!
//! Owned by #788: Typed stream block indices and rate-limit dimensions.
//!
//! A provider adapter numbers the content blocks of one response from zero,
//! in the order they start, and the client protocol's live events carry the
//! same numbers, so a block's index is also its position in the finished
//! output. The parts of a reasoning summary are numbered from zero within
//! their block.
//!
//! Both types are 32 bits wide, the width that the client protocol's JSON
//! Schema has always given a block index (`uint32`), so a value always fits
//! the protocol and a TypeScript `number`. Both serialize as plain integers.
//! A decoder that would need more indices than 32 bits can count fails the
//! stream; [`checked_next`](BlockIndex::checked_next) and `TryFrom<usize>`
//! report it.
//!
//! A provider's own index on the wire, such as the Responses `output_index`
//! or the Messages `index` of a content block, is not a block index. A
//! decoder keeps it as a plain integer, calls it a wire index, and assigns
//! the block index itself.
//!
//! # Rules
//!
//! - Keep both types 32 bits wide: the client protocol's schema gives them
//!   `uint32` and `uint`, and TypeScript reads them as `number`.

// `position` widens a `u32` to a `usize`, which loses nothing on any target
// whose pointers are at least 32 bits wide.
const _: () = assert!(u32::BITS <= usize::BITS, "a u32 must fit in a usize");

/// Defines a 32-bit index type with the shared constructors, accessors and
/// conversions. The doc comment in front of the name becomes the type's.
macro_rules! index_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            ::core::clone::Clone,
            ::core::marker::Copy,
            ::core::default::Default,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::cmp::PartialOrd,
            ::core::cmp::Ord,
            ::core::hash::Hash,
            ::serde::Serialize,
            ::serde::Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(u32);

        impl $name {
            /// Index 0, the first.
            pub const FIRST: Self = Self(0);

            /// The index numbered `index`, counting from 0.
            #[must_use]
            pub const fn new(index: u32) -> Self {
                Self(index)
            }

            /// The index as a number.
            #[must_use]
            pub const fn get(self) -> u32 {
                self.0
            }

            /// The index as a position in a slice, such as the blocks of a
            /// finished response.
            #[must_use]
            pub const fn position(self) -> usize {
                self.0 as usize
            }

            /// Every index in order, from [`FIRST`](Self::FIRST) to
            /// `u32::MAX`. Zip it with a slice to number the slice's
            /// elements.
            pub fn all() -> impl ::core::iter::Iterator<Item = Self> {
                (0..=u32::MAX).map(Self)
            }

            /// The index after this one, or `None` if this one is
            /// `u32::MAX`.
            #[must_use]
            pub const fn checked_next(self) -> ::core::option::Option<Self> {
                match self.0.checked_add(1) {
                    ::core::option::Option::Some(next) => ::core::option::Option::Some(Self(next)),
                    ::core::option::Option::None => ::core::option::Option::None,
                }
            }
        }

        impl ::core::convert::From<u32> for $name {
            fn from(index: u32) -> Self {
                Self(index)
            }
        }

        impl ::core::convert::From<$name> for u32 {
            fn from(index: $name) -> Self {
                index.0
            }
        }

        /// The index at a position in a slice. Fails when the position is
        /// beyond `u32::MAX`.
        impl ::core::convert::TryFrom<usize> for $name {
            type Error = ::core::num::TryFromIntError;

            fn try_from(position: usize) -> ::core::result::Result<Self, Self::Error> {
                <u32 as ::core::convert::TryFrom<usize>>::try_from(position).map(Self)
            }
        }

        /// The bare number, as for `std::num::NonZero`, so a list of
        /// indices in a message reads `[0, 2]`.
        impl ::core::fmt::Debug for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                ::core::fmt::Debug::fmt(&self.0, f)
            }
        }

        impl ::core::fmt::Display for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                ::core::fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

index_type! {
    /// The index of a content block in one response: 0 for the first block
    /// to start, 1 for the next, and so on. It is also the block's position
    /// in the finished output.
    ///
    /// It serializes as a plain integer, and `Display` and `Debug` both
    /// print the number.
    ///
    /// ```
    /// use verona_types::BlockIndex;
    ///
    /// let first = BlockIndex::FIRST;
    /// let second = first.checked_next().expect("a second index");
    /// assert_eq!(second, BlockIndex::new(1));
    /// assert_eq!(second.position(), 1);
    /// assert_eq!(second.to_string(), "1");
    /// assert_eq!(serde_json::to_string(&second)?, "1");
    /// assert_eq!(serde_json::from_str::<BlockIndex>("1")?, second);
    /// assert_eq!(BlockIndex::try_from(2_usize), Ok(BlockIndex::new(2)));
    /// assert_eq!(BlockIndex::new(u32::MAX).checked_next(), None);
    ///
    /// let numbered: Vec<_> = BlockIndex::all().zip(["a", "b"]).collect();
    /// assert_eq!(numbered, [(BlockIndex::new(0), "a"), (BlockIndex::new(1), "b")]);
    /// # Ok::<(), serde_json::Error>(())
    /// ```
    BlockIndex
}

index_type! {
    /// The index of a part of a reasoning block's summary: 0 for the first
    /// part, 1 for the next, and so on. Parts start in order.
    ///
    /// It serializes as a plain integer, and `Display` and `Debug` both
    /// print the number.
    ///
    /// ```
    /// use verona_types::SummaryPartIndex;
    ///
    /// let part = SummaryPartIndex::new(2);
    /// assert_eq!(part.get(), 2);
    /// assert_eq!(part.position(), 2);
    /// assert_eq!(serde_json::to_string(&part)?, "2");
    /// assert_eq!(serde_json::from_str::<SummaryPartIndex>("2")?, part);
    /// # Ok::<(), serde_json::Error>(())
    /// ```
    SummaryPartIndex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_index_is_zero_and_the_default() {
        assert_eq!(BlockIndex::FIRST.get(), 0);
        assert_eq!(BlockIndex::default(), BlockIndex::FIRST);
        assert_eq!(SummaryPartIndex::FIRST.get(), 0);
        assert_eq!(SummaryPartIndex::default(), SummaryPartIndex::FIRST);
    }

    #[test]
    fn checked_next_counts_up_to_the_last_index() {
        assert_eq!(
            BlockIndex::new(41).checked_next(),
            Some(BlockIndex::new(42))
        );
        assert_eq!(
            BlockIndex::new(u32::MAX - 1).checked_next(),
            Some(BlockIndex::new(u32::MAX))
        );
        assert_eq!(BlockIndex::new(u32::MAX).checked_next(), None);
        assert_eq!(SummaryPartIndex::new(u32::MAX).checked_next(), None);
    }

    #[test]
    fn all_counts_up_from_the_first_index() {
        let mut all = BlockIndex::all();
        assert_eq!(all.next(), Some(BlockIndex::FIRST));
        assert_eq!(all.next(), Some(BlockIndex::new(1)));
        assert_eq!(
            SummaryPartIndex::all().nth(3),
            Some(SummaryPartIndex::new(3))
        );
    }

    #[test]
    fn a_position_beyond_u32_is_refused() {
        let last = usize::try_from(u32::MAX).expect("a u32 fits in a usize");
        assert_eq!(BlockIndex::try_from(last), Ok(BlockIndex::new(u32::MAX)));
        assert_eq!(BlockIndex::new(u32::MAX).position(), last);
        if let Some(beyond) = last.checked_add(1) {
            assert!(BlockIndex::try_from(beyond).is_err());
            assert!(SummaryPartIndex::try_from(beyond).is_err());
        }
    }

    #[test]
    fn the_serde_form_is_a_plain_integer() -> Result<(), serde_json::Error> {
        let index = BlockIndex::new(u32::MAX);
        assert_eq!(serde_json::to_string(&index)?, "4294967295");
        assert_eq!(serde_json::from_str::<BlockIndex>("4294967295")?, index);
        assert!(serde_json::from_str::<BlockIndex>("4294967296").is_err());
        assert!(serde_json::from_str::<BlockIndex>("-1").is_err());
        assert!(serde_json::from_str::<SummaryPartIndex>("\"1\"").is_err());
        Ok(())
    }

    #[test]
    fn the_number_converts_both_ways() {
        assert_eq!(BlockIndex::from(7_u32), BlockIndex::new(7));
        assert_eq!(u32::from(BlockIndex::new(7)), 7);
        assert_eq!(SummaryPartIndex::from(7_u32).get(), 7);
        assert_eq!(u32::from(SummaryPartIndex::new(7)), 7);
        assert_eq!(SummaryPartIndex::new(7).to_string(), "7");
    }

    #[test]
    fn debug_prints_the_bare_number() {
        assert_eq!(format!("{:?}", BlockIndex::new(3)), "3");
        assert_eq!(
            format!("{:?}", [BlockIndex::new(0), BlockIndex::new(2)]),
            "[0, 2]"
        );
        assert_eq!(format!("{:?}", SummaryPartIndex::new(1)), "1");
    }
}
