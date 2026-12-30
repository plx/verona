//! Tool names, their namespaces and the grammar for qualified names (#767).
//!
//! # Rules
//!
//! A [`ToolName`] preserves every spelling, including unknown names from
//! providers and old sessions. A [`ToolNamespace`] is validated at every
//! boundary. Local names may contain the separator and start or end with
//! underscores, so only the namespace is subject to those restrictions.
//!
//! A spelling alone does not establish a tool's origin. Use the registry
//! for identity and access decisions.

use crate::{BuiltinTool, escape::Escaped};

/// Separator after a namespace or MCP server.
pub const NAMESPACE_SEPARATOR: &str = "__";

/// Prefix of an MCP name or selector, before the server.
pub const MCP_PREFIX: &str = "mcp__";

crate::string_id! {
    /// The complete name used in a tool call, qualified or bare.
    pub struct ToolName(String);
}

// External protocols own their strings. Moving a name into one of those
// fields preserves both its spelling and its original allocation.
impl From<ToolName> for String {
    fn from(name: ToolName) -> Self {
        name.0
    }
}

crate::validated_string! {
    /// A single extension namespace or MCP server name.
    pub struct ToolNamespace(String);
    error = InvalidToolNamespace;
    validate = ToolNamespace::validate;
}

/// Why a namespace cannot appear in a registered tool name.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid tool name `{}`: {reason}", Escaped::line(name))]
pub struct InvalidToolNamespace {
    name: String,
    reason: &'static str,
}

impl ToolNamespace {
    fn validate(name: &str) -> Result<(), InvalidToolNamespace> {
        let reason = if name.is_empty() {
            "a namespace cannot be empty"
        } else if !ToolName::valid_local_name(name) {
            "a namespace may contain only ASCII letters, digits, `_` and `-`"
        } else if name.contains(NAMESPACE_SEPARATOR) || name.starts_with('_') || name.ends_with('_')
        {
            "a namespace cannot contain `__` or start or end with `_`"
        } else {
            return Ok(());
        };
        Err(InvalidToolNamespace {
            name: name.to_owned(),
            reason,
        })
    }

    /// The text before an extension's local tool name.
    #[must_use]
    pub fn extension_prefix(&self) -> String {
        format!("{self}{NAMESPACE_SEPARATOR}")
    }

    /// The text before the local name of an MCP tool or prompt.
    #[must_use]
    pub fn mcp_prefix(&self) -> String {
        format!("{MCP_PREFIX}{self}{NAMESPACE_SEPARATOR}")
    }
}

/// The parts of a model-facing name. An MCP spelling takes precedence
/// over an extension named `mcp` with a separator in its local name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolNameParts<'a> {
    /// A recognized unqualified name.
    Builtin(BuiltinTool),
    /// A tool supplied under an extension namespace.
    Extension {
        /// Name of the extension.
        namespace: ToolNamespace,
        /// Name inside the extension.
        local: &'a str,
    },
    /// A tool supplied by an MCP server.
    Mcp {
        /// Name of the server.
        server: ToolNamespace,
        /// Name inside the server.
        local: &'a str,
    },
    /// An unqualified or unrecognized spelling, preserved exactly.
    Other(&'a str),
}

impl ToolName {
    /// Bytes reserved for this name's text, including spare capacity.
    /// Suspended scripts charge the allocation against their memory limit.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Classify this spelling without consulting the registry.
    #[must_use]
    pub fn parts(&self) -> ToolNameParts<'_> {
        ToolNameParts::parse(self.as_str())
    }

    /// Whether a name can be registered within a source. The registry
    /// applies its byte limit after qualification.
    #[must_use]
    pub fn valid_local_name(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    }

    /// Split an MCP-prefixed spelling into server and optional local text.
    ///
    /// This also accepts selectors such as a bare server or a wildcard,
    /// and preserves malformed inputs for conservative checks on old records.
    /// Use [`Self::parts`] for validated name components.
    #[must_use]
    pub fn split_mcp(text: &str) -> Option<(&str, Option<&str>)> {
        let suffix = text.strip_prefix(MCP_PREFIX)?;
        Some(match suffix.split_once(NAMESPACE_SEPARATOR) {
            Some((server, local)) => (server, Some(local)),
            None => (suffix, None),
        })
    }
}

impl<'a> ToolNameParts<'a> {
    /// Classify a borrowed name. Splitting only at the namespace boundary
    /// keeps separators inside a local name intact.
    #[must_use]
    pub fn parse(name: &'a str) -> Self {
        if let Some((server, Some(local))) = ToolName::split_mcp(name)
            && ToolName::valid_local_name(local)
            && let Ok(server) = ToolNamespace::new(server)
        {
            return Self::Mcp { server, local };
        }
        if let Some((namespace, local)) = name.split_once(NAMESPACE_SEPARATOR)
            && ToolName::valid_local_name(local)
            && let Ok(namespace) = ToolNamespace::new(namespace)
        {
            return Self::Extension { namespace, local };
        }
        BuiltinTool::from_name(name).map_or(Self::Other(name), Self::Builtin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_validate_before_registration_and_on_deserialization() {
        for text in [
            "",
            "git hub",
            "a__b",
            "_ext",
            "ext_",
            "my.server",
            "café",
            "a/b",
            "_",
        ] {
            assert!(ToolNamespace::new(text).is_err(), "{text:?}");
            assert!(text.parse::<ToolNamespace>().is_err(), "{text:?}");
            assert!(serde_json::from_value::<ToolNamespace>(serde_json::json!(text)).is_err());
        }
        for text in ["a", "A42", "-", "server-name", "a_b", "one_two_three"] {
            let namespace = ToolNamespace::new(text).unwrap();
            let json = serde_json::to_string(text).unwrap();
            assert_eq!(serde_json::to_string(&namespace).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<ToolNamespace>(&json).unwrap(),
                namespace
            );
        }
        assert_eq!(
            ToolNamespace::new("a\nb").unwrap_err().to_string(),
            r"invalid tool name `a\nb`: a namespace may contain only ASCII letters, digits, `_` and `-`"
        );
    }

    #[test]
    fn tool_names_retain_even_unrecognized_recorded_spellings() {
        for text in [
            "",
            "Provider.Tool",
            "unknown",
            "mcp__bad.server__read",
            "old\nname",
        ] {
            let json = serde_json::to_string(text).unwrap();
            let name = serde_json::from_str::<ToolName>(&json).unwrap();
            assert_eq!(name.as_str(), text);
            assert_eq!(name.parts(), ToolNameParts::Other(text));
            assert_eq!(serde_json::to_string(&name).unwrap(), json);
        }
    }

    #[test]
    fn qualified_names_keep_the_entire_local_name() {
        assert_eq!(
            ToolName::new("read").parts(),
            ToolNameParts::Builtin(BuiltinTool::Read)
        );
        assert_eq!(
            ToolNameParts::parse("notes__read__more"),
            ToolNameParts::Extension {
                namespace: "notes".parse().unwrap(),
                local: "read__more",
            }
        );
        assert_eq!(
            ToolNameParts::parse("mcp__notes___read__more_"),
            ToolNameParts::Mcp {
                server: "notes".parse().unwrap(),
                local: "_read__more_",
            }
        );
        assert_eq!(
            ToolNameParts::parse("mcp__read"),
            ToolNameParts::Extension {
                namespace: "mcp".parse().unwrap(),
                local: "read",
            }
        );
    }

    #[test]
    fn selectors_can_omit_the_tool_or_include_wildcards() {
        assert_eq!(ToolName::split_mcp("mcp__notes"), Some(("notes", None)));
        assert_eq!(
            ToolName::split_mcp("mcp__notes__*"),
            Some(("notes", Some("*")))
        );
        assert_eq!(
            ToolName::split_mcp("mcp__*__read_*"),
            Some(("*", Some("read_*")))
        );
        assert_eq!(ToolName::split_mcp("extension__read"), None);
        assert_eq!(
            ToolNameParts::parse("mcp__notes__*"),
            ToolNameParts::Other("mcp__notes__*")
        );
    }
}
