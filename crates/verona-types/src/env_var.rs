//! [`EnvVarName`], the name of an environment variable, and
//! [`InvalidEnvVarName`].
//!
//! Owned by #769. Configuration, an editor and a stored login snapshot give
//! these names as text. Constants in the code name the rest.
//!
//! # Rules
//!
//! - A name is not empty and has no `=` and no NUL byte. A child process gets
//!   its environment as `NAME=value` strings that end in a NUL. A name with an
//!   `=` would set another variable, which a check by exact name misses.
//! - The rule is no narrower than that. POSIX lets a name hold other
//!   characters, so `MY.VAR` is valid.
//! - [`InvalidEnvVarName`] says which rule failed and never repeats the name.
//!   Someone who mixes up a name and its value can put a secret there.
//! - Two names are equal only if their text is, also on Windows, where the
//!   system ignores case.

use std::borrow::{Borrow, Cow};
use std::ffi::OsStr;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Why text is not an [`EnvVarName`]. It leaves the text out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidEnvVarName {
    /// The name is empty.
    #[error("the name of an environment variable must not be empty")]
    Empty,
    /// The name holds an `=`.
    #[error("the name of an environment variable must not contain `=`")]
    EqualsSign,
    /// The name holds a NUL byte.
    #[error("the name of an environment variable must not contain a NUL byte")]
    Nul,
}

/// The one check, which also runs at compile time.
const fn check(name: &str) -> Result<(), InvalidEnvVarName> {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return Err(InvalidEnvVarName::Empty);
    }
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'=' => return Err(InvalidEnvVarName::EqualsSign),
            0 => return Err(InvalidEnvVarName::Nul),
            _ => i += 1,
        }
    }
    Ok(())
}

/// The name of an environment variable: not empty, with no `=` and no NUL.
///
/// A validated string, as the crate documentation describes. It is written by
/// hand so that a constant can hold one ([`Self::from_static`]).
///
/// ```
/// use std::collections::BTreeSet;
/// use verona_types::EnvVarName;
///
/// let names = BTreeSet::from([EnvVarName::new("PATH")?, "MY.VAR".parse()?]);
/// assert!(names.contains("PATH"));
/// for refused in ["", "PATH=x", "PATH\0"] {
///     assert!(EnvVarName::new(refused).is_err(), "{refused:?}");
/// }
/// # Ok::<(), verona_types::InvalidEnvVarName>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EnvVarName(Cow<'static, str>);

impl EnvVarName {
    /// Checks `name` and wraps it.
    ///
    /// # Errors
    ///
    /// Says which rule `name` breaks, without repeating it.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidEnvVarName> {
        let name = name.into();
        check(&name)?;
        Ok(Self(Cow::Owned(name)))
    }

    /// Names a variable known when the code is compiled, by the same rule as
    /// [`Self::new`].
    ///
    /// ```
    /// use verona_types::EnvVarName;
    ///
    /// const NAME: EnvVarName = EnvVarName::from_static("CARGO_HOME");
    /// # assert_eq!(NAME.as_str(), "CARGO_HOME");
    /// ```
    ///
    /// In a `const` item an invalid name does not compile:
    ///
    /// ```compile_fail,E0080
    /// use verona_types::EnvVarName;
    ///
    /// const NAME: EnvVarName = EnvVarName::from_static("CARGO_HOME=x");
    /// # assert_eq!(NAME.as_str(), "CARGO_HOME");
    /// ```
    ///
    /// # Panics
    ///
    /// If `name` is empty or has an `=` or a NUL byte. In a `const` item the
    /// panic is a compile error.
    #[must_use]
    pub const fn from_static(name: &'static str) -> Self {
        assert!(
            check(name).is_ok(),
            "the name of an environment variable is not empty and has no `=` or NUL byte"
        );
        Self(Cow::Borrowed(name))
    }

    /// The name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EnvVarName {
    type Error = InvalidEnvVarName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl TryFrom<&str> for EnvVarName {
    type Error = InvalidEnvVarName;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl FromStr for EnvVarName {
    type Err = InvalidEnvVarName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl From<EnvVarName> for String {
    fn from(name: EnvVarName) -> Self {
        name.0.into_owned()
    }
}

impl fmt::Display for EnvVarName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for EnvVarName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Lets a name be passed to `Command::env` and `std::env::var_os`.
impl AsRef<OsStr> for EnvVarName {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.as_str())
    }
}

impl Borrow<str> for EnvVarName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    #[test]
    fn a_name_is_not_empty_and_has_no_equals_sign_or_nul() {
        for (refused, rule) in [
            ("", InvalidEnvVarName::Empty),
            ("=", InvalidEnvVarName::EqualsSign),
            ("A=B", InvalidEnvVarName::EqualsSign),
            ("A=", InvalidEnvVarName::EqualsSign),
            ("\0", InvalidEnvVarName::Nul),
            ("A\0B", InvalidEnvVarName::Nul),
        ] {
            assert_eq!(EnvVarName::new(refused), Err(rule), "{refused:?}");
            assert_eq!(EnvVarName::try_from(refused), Err(rule), "{refused:?}");
            assert_eq!(EnvVarName::try_from(refused.to_owned()), Err(rule));
            assert_eq!(refused.parse::<EnvVarName>(), Err(rule), "{refused:?}");
            let json = serde_json::to_string(refused).expect("a string");
            let error = serde_json::from_str::<EnvVarName>(&json).expect_err("refused");
            assert!(error.to_string().contains(&rule.to_string()), "{error}");
        }
        for accepted in ["PATH", "MY.VAR", "lower case", "1", "\u{fc}ber"] {
            let name = EnvVarName::new(accepted).expect(accepted);
            assert_eq!(name.as_str(), accepted);
            assert_eq!(name.to_string(), accepted);
            assert_eq!(AsRef::<OsStr>::as_ref(&name), accepted);
        }
    }

    #[test]
    fn a_refusal_leaves_the_name_out() {
        for refused in ["SENTINEL=x", "SENTINEL\0"] {
            let error = EnvVarName::new(refused).expect_err("refused");
            assert!(!format!("{error} {error:?}").contains("SENTINEL"));
        }
    }

    #[test]
    fn a_name_is_a_plain_json_string_and_map_key() {
        const PATH: EnvVarName = EnvVarName::from_static("PATH");
        let json = serde_json::to_string(&PATH).expect("serialize");
        assert_eq!(json, r#""PATH""#);
        let read: EnvVarName = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(read, PATH);

        let map = r#"{"MY.VAR":"1","PATH":"/bin"}"#;
        let read: BTreeMap<EnvVarName, String> = serde_json::from_str(map).expect("a map");
        assert_eq!(read.get("PATH").map(String::as_str), Some("/bin"));
        assert_eq!(serde_json::to_string(&read).expect("serialize"), map);
        assert!(serde_json::from_str::<BTreeMap<EnvVarName, String>>(r#"{"A=B":""}"#).is_err());
        // A constant and a name read at run time have one hash.
        assert_eq!(HashMap::from([(PATH, 1)]).get("PATH"), Some(&1));
    }

    #[test]
    #[should_panic(expected = "has no `=` or NUL byte")]
    fn a_static_name_obeys_the_same_rule() {
        #[expect(clippy::let_underscore_must_use, reason = "the call panics")]
        let _ = EnvVarName::from_static("A=B");
    }
}
