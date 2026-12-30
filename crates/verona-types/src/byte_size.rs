//! [`ByteSize`], a count of bytes, and the two ways to write one.
//!
//! Owned by the issue "Byte sizes and durations as types, not bare
//! integers" (#774).
//!
//! A limit that a person or the model reads is written exactly, by
//! `Display`: `32 KiB`, `1 MiB`, `1500 bytes`. A size that was measured,
//! such as the length of a file, may be written to one decimal instead,
//! through [`ByteSize::approximate`]: `1.5 KiB`, `16.0 MiB`. Code names the
//! approximate form where it uses it, so a limit is never rounded by
//! accident.
//!
//! # Rules
//!
//! - Keep `Display` exact: `N MiB`, `N KiB` or `N bytes`. Tool descriptions
//!   print it and are frozen into session preambles, so a changed rule
//!   changes text that sessions already stored.
//! - Offer a rounded form only as a named method, as
//!   [`ByteSize::approximate`] is.
//! - Keep the conversion to `usize` checked, as [`ByteSize::to_usize`] is.

use core::fmt;

use serde::{Deserialize, Serialize};

/// Bytes in a KiB.
const KIB: u64 = 1024;
/// Bytes in a MiB.
const MIB: u64 = 1024 * KIB;

/// A count of bytes.
///
/// It serializes as a bare `u64` count of bytes (#939). It becomes a buffer
/// length only through [`to_usize`](Self::to_usize), which fails when the
/// count does not fit, as it can on a 32-bit target.
///
/// `Display` writes the count exactly, in the largest unit that divides it:
/// a whole number of MiB as `N MiB`, else a whole number of KiB as `N KiB`,
/// else `N bytes` (`1 byte`). No larger unit is used, so 1 GiB is
/// `1024 MiB`. [`approximate`](Self::approximate) writes a measured size to
/// one decimal instead.
///
/// ```
/// use verona_types::ByteSize;
///
/// const CAP: ByteSize = ByteSize::from_kib(32);
///
/// assert_eq!(CAP.get(), 32 * 1024);
/// assert_eq!(CAP.to_string(), "32 KiB");
/// assert_eq!(ByteSize::new(1000).to_string(), "1000 bytes");
/// assert_eq!(ByteSize::new(1536).approximate().to_string(), "1.5 KiB");
/// assert!(ByteSize::from_len("text".len()) < CAP);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ByteSize(u64);

impl ByteSize {
    /// A count of `bytes` bytes.
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    /// `kib` KiB, of 1024 bytes each.
    ///
    /// # Panics
    ///
    /// Panics if the count of bytes overflows `u64`. In a `const` item the
    /// overflow is a compile error.
    #[must_use]
    pub const fn from_kib(kib: u64) -> Self {
        match kib.checked_mul(KIB) {
            Some(bytes) => Self(bytes),
            #[expect(
                clippy::panic,
                reason = "a const function can refuse a value in no other way, and in a const item this is a compile error"
            )]
            None => panic!("the byte size overflows u64"),
        }
    }

    /// `mib` MiB, of 1024 KiB each.
    ///
    /// # Panics
    ///
    /// Panics if the count of bytes overflows `u64`. In a `const` item the
    /// overflow is a compile error.
    #[must_use]
    pub const fn from_mib(mib: u64) -> Self {
        match mib.checked_mul(MIB) {
            Some(bytes) => Self(bytes),
            #[expect(
                clippy::panic,
                reason = "a const function can refuse a value in no other way, and in a const item this is a compile error"
            )]
            None => panic!("the byte size overflows u64"),
        }
    }

    /// The length of a buffer or a string, such as `str::len` or
    /// `Vec::len`.
    ///
    /// The conversion is exact: `usize` is at most 64 bits wide on every
    /// target Rust supports.
    #[must_use]
    pub const fn from_len(len: usize) -> Self {
        Self(len as u64)
    }

    /// The count of bytes.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The count as a buffer length, or `None` when it does not fit in a
    /// `usize`, as a count of 4 GiB or more does not on a 32-bit target.
    #[must_use]
    pub fn to_usize(self) -> Option<usize> {
        // The conversion's only failure is that the count does not fit.
        usize::try_from(self.0).ok()
    }

    /// Writes this size to one decimal place, for a size that was measured
    /// rather than chosen. See [`ApproximateByteSize`].
    #[must_use]
    pub const fn approximate(self) -> ApproximateByteSize {
        ApproximateByteSize(self)
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            n if n >= MIB && n.is_multiple_of(MIB) => write!(f, "{} MiB", n / MIB),
            n if n >= KIB && n.is_multiple_of(KIB) => write!(f, "{} KiB", n / KIB),
            1 => f.write_str("1 byte"),
            n => write!(f, "{n} bytes"),
        }
    }
}

/// A [`ByteSize`] written for people to one decimal place, made by
/// [`ByteSize::approximate`].
///
/// A size under 1 KiB is written exactly, as `Display` on [`ByteSize`]
/// writes it: `0 bytes`, `1 byte`, `1023 bytes`. A larger size is written
/// in the largest of KiB, MiB, GiB and TiB that leaves at least 1, cut (not
/// rounded) to one decimal: `1.5 KiB`, `16.0 MiB`, `5.5 GiB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ApproximateByteSize(ByteSize);

impl fmt::Display for ApproximateByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
        let bytes = self.0.get();
        if bytes < KIB {
            return fmt::Display::fmt(&self.0, f);
        }
        let mut unit = KIB;
        let mut index = 0;
        while index + 1 < UNITS.len() && bytes / unit >= 1024 {
            unit *= 1024;
            index += 1;
        }
        let tenths = u128::from(bytes) * 10 / u128::from(unit);
        write!(f, "{}.{} {}", tenths / 10, tenths % 10, UNITS[index])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_sizes_keep_the_integer_json_and_toml_forms() {
        #[derive(Serialize, Deserialize)]
        struct Limit<T> {
            bytes: T,
        }

        for bytes in [0, 1, 32 * 1024, u64::MAX] {
            let size = ByteSize::new(bytes);
            let json = serde_json::to_string(&bytes).unwrap();
            assert_eq!(serde_json::to_string(&size).unwrap(), json);
            assert_eq!(serde_json::from_str::<ByteSize>(&json).unwrap(), size);
        }
        // TOML integers are signed and a document needs a table.
        for bytes in [0, 1, 32 * 1024, i64::MAX as u64] {
            let size = ByteSize::new(bytes);
            let toml = toml::to_string(&Limit { bytes }).unwrap();
            assert_eq!(toml::to_string(&Limit { bytes: size }).unwrap(), toml);
            assert_eq!(
                toml::from_str::<Limit<ByteSize>>(&toml).unwrap().bytes,
                size
            );
        }
    }

    #[test]
    fn the_exact_form_uses_the_largest_unit_that_divides_the_count() {
        assert_eq!(ByteSize::new(0).to_string(), "0 bytes");
        assert_eq!(ByteSize::new(1).to_string(), "1 byte");
        assert_eq!(ByteSize::new(1000).to_string(), "1000 bytes");
        assert_eq!(ByteSize::new(1024).to_string(), "1 KiB");
        assert_eq!(ByteSize::new(1536).to_string(), "1536 bytes");
        assert_eq!(ByteSize::from_kib(32).to_string(), "32 KiB");
        assert_eq!(ByteSize::from_kib(100).to_string(), "100 KiB");
        assert_eq!(ByteSize::from_mib(1).to_string(), "1 MiB");
        assert_eq!(ByteSize::from_mib(2).to_string(), "2 MiB");
        // The limits the file, patch and web tools state today.
        for mib in [16, 32, 64] {
            assert_eq!(
                ByteSize::from_len(mib * 1024 * 1024).to_string(),
                format!("{mib} MiB")
            );
        }
        assert_eq!(ByteSize::from_kib(1536).to_string(), "1536 KiB");
        assert_eq!(ByteSize::from_mib(1024).to_string(), "1024 MiB");
    }

    #[test]
    fn the_approximate_form_keeps_one_decimal() {
        assert_eq!(ByteSize::new(0).approximate().to_string(), "0 bytes");
        assert_eq!(ByteSize::new(1).approximate().to_string(), "1 byte");
        assert_eq!(ByteSize::new(1023).approximate().to_string(), "1023 bytes");
        assert_eq!(ByteSize::new(1024).approximate().to_string(), "1.0 KiB");
        assert_eq!(ByteSize::new(1536).approximate().to_string(), "1.5 KiB");
        assert_eq!(ByteSize::from_mib(16).approximate().to_string(), "16.0 MiB");
        assert_eq!(
            ByteSize::from_mib(5 * 1024 + 512).approximate().to_string(),
            "5.5 GiB"
        );
        // The decimal is cut, not rounded.
        assert_eq!(ByteSize::new(2047).approximate().to_string(), "1.9 KiB");
        assert_eq!(
            ByteSize::from_mib(3 * 1024 * 1024 * 1024)
                .approximate()
                .to_string(),
            "3072.0 TiB"
        );
    }

    #[test]
    fn constructors_agree_on_the_count() {
        const CAP: ByteSize = ByteSize::from_mib(64);
        assert_eq!(CAP.get(), 64 * 1024 * 1024);
        assert_eq!(ByteSize::from_kib(1), ByteSize::new(1024));
        assert_eq!(ByteSize::from_mib(1), ByteSize::from_kib(1024));
        assert_eq!(ByteSize::from_len("four".len()), ByteSize::new(4));
        assert!(ByteSize::new(1000) < ByteSize::from_kib(1));
    }

    #[test]
    #[should_panic(expected = "the byte size overflows u64")]
    fn a_kib_count_that_overflows_panics() {
        #[expect(clippy::let_underscore_must_use, reason = "the call panics")]
        let _ = ByteSize::from_kib(u64::MAX / 1024 + 1);
    }

    #[test]
    #[should_panic(expected = "the byte size overflows u64")]
    fn a_mib_count_that_overflows_panics() {
        #[expect(clippy::let_underscore_must_use, reason = "the call panics")]
        let _ = ByteSize::from_mib(u64::MAX / (1024 * 1024) + 1);
    }

    #[test]
    fn the_usize_conversion_is_checked() {
        assert_eq!(ByteSize::from_kib(32).to_usize(), Some(32 * 1024));
        assert_eq!(ByteSize::from_len(usize::MAX).to_usize(), Some(usize::MAX));
        let past_32_bits = ByteSize::new(u64::from(u32::MAX) + 1);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(past_32_bits.to_usize(), Some(1 << 32));
        #[cfg(not(target_pointer_width = "64"))]
        assert_eq!(past_32_bits.to_usize(), None);
    }
}
