//! Macros that define string-backed value types: [`string_id!`] for tagging
//! names and [`validated_string!`] for validated strings. The crate
//! documentation describes both shapes.
//!
//! Owned by #716.
//!
//! [`string_id!`]: crate::string_id
//! [`validated_string!`]: crate::validated_string

/// Defines a tagging name: a newtype over `String` with no rule on its value.
///
/// Write the struct as it should look, `$vis struct Name(String);`, with its
/// doc comment and any extra attributes in front. The macro adds:
///
/// - derives of `Debug`, `Clone`, `PartialEq`, `Eq`, `PartialOrd`, `Ord`,
///   `Hash`, `serde::Serialize` and `serde::Deserialize`, with
///   `#[serde(transparent)]`;
/// - `new`, which accepts any string, and `as_str`, both as visible as the
///   struct;
/// - `From<String>`, `From<&str>`, `Display`, `AsRef<str>` and `Borrow<str>`.
///
/// Attributes in front of the struct are kept, so a crate can add derives
/// such as `schemars::JsonSchema` or `ts_rs::TS` without this crate
/// depending on them. The derives name `serde`, so the calling crate must
/// depend on `serde`.
///
/// # Examples
///
/// ```
/// use std::collections::HashMap;
///
/// verona_types::string_id! {
///     /// The name of a fruit, such as `apple`.
///     pub struct Fruit(String);
/// }
///
/// let apple = Fruit::new("apple");
/// assert_eq!(apple.as_str(), "apple");
/// assert_eq!(apple.to_string(), "apple");
/// assert_eq!(serde_json::to_string(&apple)?, r#""apple""#);
///
/// let prices = HashMap::from([(apple, 3)]);
/// assert_eq!(prices.get("apple"), Some(&3));
/// # Ok::<(), serde_json::Error>(())
/// ```
#[macro_export]
macro_rules! string_id {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident(String);
    ) => {
        $(#[$meta])*
        #[derive(
            ::core::fmt::Debug,
            ::core::clone::Clone,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::cmp::PartialOrd,
            ::core::cmp::Ord,
            ::core::hash::Hash,
            ::serde::Serialize,
            ::serde::Deserialize,
        )]
        #[serde(transparent)]
        $vis struct $name(::std::string::String);

        impl $name {
            /// Wraps `value`. Any string is accepted.
            #[must_use]
            $vis fn new(value: impl ::core::convert::Into<::std::string::String>) -> Self {
                Self(value.into())
            }

            /// The value as a string slice.
            #[must_use]
            $vis fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl ::core::convert::From<::std::string::String> for $name {
            fn from(value: ::std::string::String) -> Self {
                Self(value)
            }
        }

        impl ::core::convert::From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        $crate::__string_newtype_common!($name);
    };
}

/// Defines a validated string: a newtype over `String` that checks its value
/// whenever one is built.
///
/// Write the struct as it should look, `$vis struct Name(String);`, with its
/// doc comment and any extra attributes in front, then name the error type
/// and the validation function:
///
/// - `error = E;` is the type the validation function returns on failure.
///   It must implement `Display`, because a failed deserialization reports
///   it through serde.
/// - `validate = f;` is a function, or a closure that captures nothing, of
///   type `fn(&str) -> Result<(), E>`. It accepts or rejects the text; it
///   cannot change it.
///
/// The macro adds:
///
/// - derives of `Debug`, `Clone`, `PartialEq`, `Eq`, `PartialOrd`, `Ord`,
///   `Hash`, `serde::Serialize` and `serde::Deserialize`, with
///   `#[serde(try_from = "String", into = "String")]`;
/// - `new`, which runs the validation function, and `as_str`, both as
///   visible as the struct;
/// - `TryFrom<String>`, `TryFrom<&str>` and `FromStr`, which call `new`;
/// - `From<Name> for String`, `Display`, `AsRef<str>` and `Borrow<str>`.
///
/// It adds no `From<String>`. As with [`string_id!`](crate::string_id), the
/// calling crate must depend on `serde`, and extra derives go in the
/// attributes.
///
/// # Examples
///
/// ```
/// /// Text that is not a [`Word`].
/// #[derive(Debug, thiserror::Error)]
/// #[error("{0:?} is not a word: use one or more lowercase ASCII letters")]
/// pub struct NotAWord(String);
///
/// fn check_word(text: &str) -> Result<(), NotAWord> {
///     if !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase()) {
///         Ok(())
///     } else {
///         Err(NotAWord(text.to_owned()))
///     }
/// }
///
/// verona_types::validated_string! {
///     /// One or more lowercase ASCII letters.
///     pub struct Word(String);
///     error = NotAWord;
///     validate = check_word;
/// }
///
/// let word: Word = "hello".parse()?;
/// assert_eq!(word.as_str(), "hello");
/// assert!(Word::new("Hello").is_err());
///
/// let error = serde_json::from_str::<Word>(r#""Hello""#).unwrap_err();
/// assert!(error.to_string().contains("\"Hello\" is not a word"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Only through the check
///
/// Outside the module that defines it, nothing builds a validated string
/// without running its validation function. With the type defined in a
/// module `word`, this compiles:
///
/// ```
/// # mod word {
/// #     #[derive(Debug)]
/// #     pub struct NotAWord;
/// #
/// #     impl std::fmt::Display for NotAWord {
/// #         fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
/// #             f.write_str("not a word")
/// #         }
/// #     }
/// #
/// #     fn check_word(text: &str) -> Result<(), NotAWord> {
/// #         if text.bytes().all(|b| b.is_ascii_lowercase()) { Ok(()) } else { Err(NotAWord) }
/// #     }
/// #
/// #     verona_types::validated_string! {
/// #         /// Lowercase ASCII letters.
/// #         pub struct Word(String);
/// #         error = NotAWord;
/// #         validate = check_word;
/// #     }
/// # }
/// let word = word::Word::try_from(String::from("hello"));
/// # drop(word);
/// ```
///
/// but the tuple constructor is private:
///
/// ```compile_fail,E0603
/// # mod word {
/// #     #[derive(Debug)]
/// #     pub struct NotAWord;
/// #
/// #     impl std::fmt::Display for NotAWord {
/// #         fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
/// #             f.write_str("not a word")
/// #         }
/// #     }
/// #
/// #     fn check_word(text: &str) -> Result<(), NotAWord> {
/// #         if text.bytes().all(|b| b.is_ascii_lowercase()) { Ok(()) } else { Err(NotAWord) }
/// #     }
/// #
/// #     verona_types::validated_string! {
/// #         /// Lowercase ASCII letters.
/// #         pub struct Word(String);
/// #         error = NotAWord;
/// #         validate = check_word;
/// #     }
/// # }
/// let word = word::Word(String::from("hello"));
/// # drop(word);
/// ```
///
/// and there is no `From<String>`:
///
/// ```compile_fail,E0277
/// # mod word {
/// #     #[derive(Debug)]
/// #     pub struct NotAWord;
/// #
/// #     impl std::fmt::Display for NotAWord {
/// #         fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
/// #             f.write_str("not a word")
/// #         }
/// #     }
/// #
/// #     fn check_word(text: &str) -> Result<(), NotAWord> {
/// #         if text.bytes().all(|b| b.is_ascii_lowercase()) { Ok(()) } else { Err(NotAWord) }
/// #     }
/// #
/// #     verona_types::validated_string! {
/// #         /// Lowercase ASCII letters.
/// #         pub struct Word(String);
/// #         error = NotAWord;
/// #         validate = check_word;
/// #     }
/// # }
/// let word: word::Word = String::from("hello").into();
/// # drop(word);
/// ```
///
/// Stable rustdoc does not check which error a `compile_fail` example hits.
/// CI's pinned-nightly job checks the error code each one names (#849), but
/// not the line that hits it. The first example is the same code with only
/// the last visible line changed, so it shows that the other two fail on
/// that line and nowhere else.
#[macro_export]
macro_rules! validated_string {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident(String);
        error = $error:ty;
        validate = $validate:expr;
    ) => {
        $(#[$meta])*
        #[derive(
            ::core::fmt::Debug,
            ::core::clone::Clone,
            ::core::cmp::PartialEq,
            ::core::cmp::Eq,
            ::core::cmp::PartialOrd,
            ::core::cmp::Ord,
            ::core::hash::Hash,
            ::serde::Serialize,
            ::serde::Deserialize,
        )]
        #[serde(try_from = "::std::string::String", into = "::std::string::String")]
        $vis struct $name(::std::string::String);

        impl $name {
            /// Checks `value` and wraps it.
            ///
            /// # Errors
            ///
            /// Returns the type's validation error if `value` breaks its rule.
            $vis fn new(
                value: impl ::core::convert::Into<::std::string::String>,
            ) -> ::core::result::Result<Self, $error> {
                let value = value.into();
                let validate: fn(&str) -> ::core::result::Result<(), $error> = $validate;
                validate(&value)?;
                ::core::result::Result::Ok(Self(value))
            }

            /// The value as a string slice.
            #[must_use]
            $vis fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl ::core::convert::TryFrom<::std::string::String> for $name {
            type Error = $error;

            fn try_from(value: ::std::string::String) -> ::core::result::Result<Self, $error> {
                Self::new(value)
            }
        }

        impl ::core::convert::TryFrom<&str> for $name {
            type Error = $error;

            fn try_from(value: &str) -> ::core::result::Result<Self, $error> {
                Self::new(value)
            }
        }

        impl ::core::str::FromStr for $name {
            type Err = $error;

            fn from_str(value: &str) -> ::core::result::Result<Self, $error> {
                Self::new(value)
            }
        }

        impl ::core::convert::From<$name> for ::std::string::String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        $crate::__string_newtype_common!($name);
    };
}

/// The impls that tagging names and validated strings share. Not part of the
/// public interface: call [`string_id!`](crate::string_id) or
/// [`validated_string!`](crate::validated_string) instead.
#[doc(hidden)]
#[macro_export]
macro_rules! __string_newtype_common {
    ($name:ident) => {
        impl ::core::fmt::Display for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl ::core::convert::AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl ::core::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    crate::string_id! {
        /// A tagging name for these tests.
        struct Tag(String);
    }

    /// Text that is not a [`Word`].
    #[derive(Debug, PartialEq, Eq, thiserror::Error)]
    #[error("{0:?} is not a word: use one or more lowercase ASCII letters")]
    struct NotAWord(String);

    fn check_word(text: &str) -> Result<(), NotAWord> {
        if !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase()) {
            Ok(())
        } else {
            Err(NotAWord(text.to_owned()))
        }
    }

    crate::validated_string! {
        /// A validated string for these tests.
        struct Word(String);
        error = NotAWord;
        validate = check_word;
    }

    /// Strings that need escaping in JSON, as well as plain ones.
    const SAMPLES: [&str; 4] = [
        "",
        "toolu_01A",
        "quote \" and backslash \\",
        "tab\tand \u{2026}",
    ];

    #[test]
    fn a_tagging_name_serializes_to_the_same_json_as_a_bare_string() {
        for text in SAMPLES {
            let tag = Tag::new(text);
            let bare = serde_json::to_string(text).unwrap();
            assert_eq!(serde_json::to_string(&tag).unwrap(), bare);
            assert_eq!(
                serde_json::to_value(&tag).unwrap(),
                serde_json::Value::String(text.to_owned())
            );
            assert_eq!(serde_json::from_str::<Tag>(&bare).unwrap(), tag);
        }
    }

    #[test]
    fn a_tagging_name_accepts_any_string() {
        for text in SAMPLES {
            assert_eq!(Tag::new(text).as_str(), text);
            assert_eq!(Tag::from(text), Tag::new(text));
            assert_eq!(Tag::from(text.to_owned()), Tag::new(text));
        }
    }

    #[test]
    fn a_valid_string_round_trips_through_json_as_a_bare_string() {
        let word = Word::new("hello").unwrap();
        assert_eq!(serde_json::to_string(&word).unwrap(), r#""hello""#);
        assert_eq!(serde_json::from_str::<Word>(r#""hello""#).unwrap(), word);
        assert_eq!(String::from(word), "hello");
    }

    #[test]
    fn an_invalid_string_fails_to_deserialize_with_the_validation_message() {
        for text in ["", "Hello", "two words"] {
            let json = serde_json::to_string(text).unwrap();
            let error = serde_json::from_str::<Word>(&json).unwrap_err();
            let message = NotAWord(text.to_owned()).to_string();
            assert!(
                error.to_string().contains(&message),
                "{error} does not carry {message:?}"
            );
        }
    }

    #[test]
    fn every_constructor_of_a_validated_string_runs_the_check() {
        let rejected = || Err(NotAWord("Hello".to_owned()));
        assert_eq!(Word::new("Hello"), rejected());
        assert_eq!(Word::try_from("Hello"), rejected());
        assert_eq!(Word::try_from(String::from("Hello")), rejected());
        assert_eq!("Hello".parse::<Word>(), rejected());

        let hello = Word::new("hello").unwrap();
        assert_eq!(Word::try_from("hello").as_ref(), Ok(&hello));
        assert_eq!(Word::try_from(String::from("hello")).as_ref(), Ok(&hello));
        assert_eq!("hello".parse::<Word>().as_ref(), Ok(&hello));
    }

    #[test]
    fn both_kinds_show_their_text() {
        let tag = Tag::new("toolu_01A");
        assert_eq!(tag.to_string(), "toolu_01A");
        assert_eq!(AsRef::<str>::as_ref(&tag), "toolu_01A");

        let word = Word::new("hello").unwrap();
        assert_eq!(word.as_str(), "hello");
        assert_eq!(word.to_string(), "hello");
        assert_eq!(AsRef::<str>::as_ref(&word), "hello");
    }

    #[test]
    fn both_kinds_are_found_by_str_in_a_btree_map() {
        let tags = BTreeMap::from([(Tag::new("b"), 2), (Tag::new("a"), 1)]);
        assert_eq!(tags.get("a"), Some(&1));
        assert_eq!(tags.get("b"), Some(&2));
        assert_eq!(tags.get("c"), None);

        let words = BTreeMap::from([
            (Word::new("beta").unwrap(), 2),
            (Word::new("alpha").unwrap(), 1),
        ]);
        assert_eq!(words.get("alpha"), Some(&1));
        assert_eq!(words.get("beta"), Some(&2));
        assert_eq!(words.get("gamma"), None);
    }

    #[test]
    fn both_kinds_are_found_by_str_in_a_hash_map() {
        let tags = HashMap::from([(Tag::new("b"), 2), (Tag::new("a"), 1)]);
        assert_eq!(tags.get("a"), Some(&1));
        assert_eq!(tags.get("b"), Some(&2));
        assert_eq!(tags.get("c"), None);

        let words = HashMap::from([
            (Word::new("beta").unwrap(), 2),
            (Word::new("alpha").unwrap(), 1),
        ]);
        assert_eq!(words.get("alpha"), Some(&1));
        assert_eq!(words.get("beta"), Some(&2));
        assert_eq!(words.get("gamma"), None);
    }
}
