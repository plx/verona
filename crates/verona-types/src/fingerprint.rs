//! Fingerprints: [`Blake3Digest`]s that identify something rather than
//! address a stored object, each wrapped in a type that says what was
//! hashed.
//!
//! Owned by the issue "Typed BLAKE3 fingerprints, with their stored forms
//! kept open" (#761).
//!
//! Each fingerprint keeps the text form its values were already stored in,
//! and names it. Its `FromStr` and deserializer accept only that form, so a
//! malformed value fails where it is read, not where it is used.
//!
//! - [`McpDescriptionId`], the fingerprint of an MCP tool description that a
//!   remembered approval is pinned to: bare hex, the digest's own serde
//!   form.
//!
//! # Rules
//!
//! - A fingerprint keeps the text form its values were stored in before it
//!   was typed, and its doc names that form, what was hashed and where it is
//!   stored. `FromStr` and `Deserialize` accept only that form.
//! - Its tests read a value in that form back to the same text and reject
//!   malformed ones.
//! - [`McpDescriptionId`] stays bare hex: settings files, journals and
//!   preambles hold it.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::digest::{Blake3Digest, ParseDigestError};

/// The fingerprint of one MCP tool description, which pins a remembered MCP
/// approval to the description the person approved.
///
/// **What was hashed.** `verona-mcp` computes it when it reads a server's
/// tool list: the [`Blake3Digest`] of the `serde_json` encoding of the tuple
/// of the tool's original description, before it is capped for the model,
/// its input schema and its output schema (`definition` in
/// `crates/verona-mcp/src/catalog.rs`). A change to any of the three gives a
/// new id.
///
/// **Where it is stored.** As `mcp_description_id` on a permission rule
/// (`verona_permissions::rule::Rule`), in configuration TOML under
/// `permissions.rules`, in the settings files that remembered approvals are
/// written to, and in the session journal with a session-scoped grant; in the
/// epoch preamble's map of MCP descriptions; and on a registered tool's
/// definition (`verona_tools::tool::ToolDefinition`).
///
/// **Serde mode: bare hex.** It is written and read as 64 lowercase hex
/// digits, the bare form of the digest, by `Display`, `FromStr` and serde
/// alike.
/// Deserializing accepts nothing else, so a malformed id fails when the
/// configuration, approval or preamble that holds it is read. `Debug` writes
/// `McpDescriptionId(` and the bare form.
///
/// ```
/// use verona_types::McpDescriptionId;
///
/// let hex = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
/// let id: McpDescriptionId = hex.parse()?;
/// assert_eq!(id, McpDescriptionId::of(b""));
/// assert_eq!(id.to_string(), hex);
/// assert_eq!(serde_json::to_string(&id)?, format!("\"{hex}\""));
/// assert!(hex.to_uppercase().parse::<McpDescriptionId>().is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct McpDescriptionId(Blake3Digest);

impl McpDescriptionId {
    /// Computes the id of an encoded description: the BLAKE3 digest of
    /// `encoded`.
    #[must_use]
    pub fn of(encoded: &[u8]) -> Self {
        Self(Blake3Digest::of(encoded))
    }

    /// The digest the id holds.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }
}

impl From<Blake3Digest> for McpDescriptionId {
    fn from(digest: Blake3Digest) -> Self {
        Self(digest)
    }
}

impl From<McpDescriptionId> for Blake3Digest {
    fn from(id: McpDescriptionId) -> Self {
        id.0
    }
}

impl fmt::Display for McpDescriptionId {
    /// Writes the bare form, 64 lowercase hex digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for McpDescriptionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "McpDescriptionId({self})")
    }
}

impl FromStr for McpDescriptionId {
    type Err = ParseDigestError;

    /// Parses the bare form, as [`Blake3Digest::from_hex`] does.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Blake3Digest::from_hex(text).map(Self)
    }
}

impl Serialize for McpDescriptionId {
    /// Writes the bare form as a string.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for McpDescriptionId {
    /// Reads the bare form from a string, and names the type in the error
    /// when the string is not in it.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        text.parse().map_err(|error| {
            serde::de::Error::custom(format_args!("not an MCP description id: {error}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};

    use super::McpDescriptionId;
    use crate::Blake3Digest;

    /// An id as `verona-mcp` wrote it before #761: `blake3::hash(..)` of a
    /// description, formatted with `to_string`.
    fn written_today() -> String {
        blake3::hash(br#"["echo input",{"type":"object"},null]"#).to_string()
    }

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Rule {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mcp_description_id: Option<McpDescriptionId>,
    }

    /// Text that is not 64 lowercase hex digits.
    fn malformed() -> Vec<String> {
        let hex = written_today();
        vec![
            String::new(),
            hex[..63].to_owned(),
            format!("{hex}0"),
            hex.to_uppercase(),
            format!("{}A", &hex[..63]),
            format!("{}g", &hex[..63]),
            format!("{}-", &hex[..63]),
            format!("blake3:{hex}"),
            format!(" {hex}"),
        ]
    }

    #[test]
    fn the_id_is_the_digest_of_the_encoded_description() {
        let encoded = br#"["echo input",{"type":"object"},null]"#;
        let id = McpDescriptionId::of(encoded);
        assert_eq!(id.to_string(), written_today());
        assert_eq!(id.as_digest(), &Blake3Digest::of(encoded));
        assert_eq!(McpDescriptionId::from(Blake3Digest::of(encoded)), id);
        assert_eq!(Blake3Digest::from(id), Blake3Digest::of(encoded));
        assert_eq!(format!("{id:?}"), format!("McpDescriptionId({id})"));
    }

    #[test]
    fn an_id_written_today_reads_and_writes_the_same_text() {
        let hex = written_today();
        let id: McpDescriptionId = hex.parse().unwrap();
        assert_eq!(id.to_string(), hex);

        let json = format!(r#"{{"mcp_description_id":"{hex}"}}"#);
        let rule: Rule = serde_json::from_str(&json).unwrap();
        assert_eq!(rule.mcp_description_id, Some(id));
        assert_eq!(serde_json::to_string(&rule).unwrap(), json);
        assert_eq!(serde_json::to_string(&Rule::default()).unwrap(), "{}");

        // The preamble keys the ids by tool name.
        let map = format!(r#"{{"mcp__notes__archive":"{hex}"}}"#);
        let ids: BTreeMap<String, McpDescriptionId> = serde_json::from_str(&map).unwrap();
        assert_eq!(serde_json::to_string(&ids).unwrap(), map);
    }

    #[test]
    fn a_malformed_id_does_not_read() {
        for bad in malformed() {
            assert!(bad.parse::<McpDescriptionId>().is_err(), "{bad:?} parsed");
            let json = serde_json::json!({ "mcp_description_id": bad });
            let error = serde_json::from_value::<Rule>(json).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "not an MCP description id: invalid digest {bad:?}: expected 64 lowercase hexadecimal characters"
                )
            );
        }
        assert!(serde_json::from_str::<Rule>(r#"{"mcp_description_id":7}"#).is_err());
    }
}
