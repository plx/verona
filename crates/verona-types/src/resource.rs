//! Logical addresses of native resources (#1578).
//!
//! # Rules
//!
//! - Root, package segments and target each match `[a-z][a-z0-9_-]*`.
//!   A slash separates package segments. There is no decoding or cleanup.
//! - A declaration can contain a relative [`ResourceRef`]. Expand it against
//!   the declaring [`ResourcePackage`] before comparing or storing labels.
//! - Aliases, command syntax, modes, sections and pointers are separate from
//!   the address. A label says nothing about visibility or authority.
//! - A [`ManualSelection`] (#1585) names a whole manual or one declared
//!   section. It carries no arguments, revision or permission.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Why a native address cannot be parsed or expanded. Never echoes input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LabelError {
    /// A root, path segment or target violates the identifier grammar.
    #[error("expected a name matching [a-z][a-z0-9_-]*")]
    Name,
    /// A delimiter or component is missing.
    #[error("expected @root//package:name, //package:name or :name")]
    Syntax,
    /// Relative addresses need an explicit referring package.
    #[error("relative resource reference requires a referring package")]
    MissingPackage,
}

fn check_name(value: &str) -> Result<(), LabelError> {
    let mut bytes = value.bytes();
    if bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        Ok(())
    } else {
        Err(LabelError::Name)
    }
}

crate::validated_string! {
    /// A logical root selected by the host, such as `workspace`.
    pub struct ResourceRoot(String);
    error = LabelError;
    validate = check_name;
}

impl ResourceRoot {
    /// The root whose built-in exports the host protects against shadowing.
    #[must_use]
    pub fn is_builtin(&self) -> bool {
        self.as_str() == "builtin"
    }
}

crate::validated_string! {
    /// One or more slash-separated package segments within a logical root.
    pub struct PackagePath(String);
    error = LabelError;
    validate = |value: &str| value.split('/').try_for_each(check_name);
}

crate::validated_string! {
    /// A resource name within a package or alias namespace.
    pub struct ResourceName(String);
    error = LabelError;
    validate = check_name;
}

/// The declaring package, independent of the installation directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ResourcePackage {
    /// Host-selected logical root.
    pub root: ResourceRoot,
    /// Address within that root.
    pub path: PackagePath,
}

impl ResourcePackage {
    /// An absolute label in this package.
    #[must_use]
    pub fn label(&self, name: ResourceName) -> ResourceLabel {
        ResourceLabel {
            package: self.clone(),
            name,
        }
    }
}

impl fmt::Display for ResourcePackage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}//{}", self.root, self.path)
    }
}

/// A canonical absolute label. Serde accepts only the full spelling.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ResourceLabel {
    /// The package that declares the resource.
    pub package: ResourcePackage,
    /// The target within the package.
    pub name: ResourceName,
}

impl fmt::Display for ResourceLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.package, self.name)
    }
}

impl FromStr for ResourceLabel {
    type Err = LabelError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse::<ResourceRef>()?.expand(None)
    }
}

impl TryFrom<String> for ResourceLabel {
    type Error = LabelError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<ResourceLabel> for String {
    fn from(label: ResourceLabel) -> Self {
        label.to_string()
    }
}

/// A resolved manual request shared by commands, tools and the engine.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualSelection {
    /// Absolute identity of the manual, independent of its aliases.
    pub label: ResourceLabel,
    /// A declared section, or the whole manual when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<ResourceName>,
}

/// A declaration before resolving its explicit package context.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum ResourceRef {
    /// `@root//package:name`.
    Absolute(ResourceLabel),
    /// `//package:name` in the referring root.
    InRoot(PackagePath, ResourceName),
    /// `:name` in the referring package.
    Local(ResourceName),
}

impl FromStr for ResourceRef {
    type Err = LabelError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (package, target) = value.split_once(':').ok_or(LabelError::Syntax)?;
        let name = ResourceName::new(target)?;
        if package.is_empty() {
            return Ok(Self::Local(name));
        }
        let (prefix, path) = package.split_once("//").ok_or(LabelError::Syntax)?;
        let path = PackagePath::new(path)?;
        if prefix.is_empty() {
            return Ok(Self::InRoot(path, name));
        }
        let root = ResourceRoot::new(prefix.strip_prefix('@').ok_or(LabelError::Syntax)?)?;
        Ok(Self::Absolute(ResourceLabel {
            package: ResourcePackage { root, path },
            name,
        }))
    }
}

impl TryFrom<String> for ResourceRef {
    type Error = LabelError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl ResourceRef {
    /// Resolve either shorthand in the declaration's own package, without I/O.
    ///
    /// # Errors
    ///
    /// A relative reference fails when the caller supplied no package.
    pub fn expand(self, from: Option<&ResourcePackage>) -> Result<ResourceLabel, LabelError> {
        match self {
            Self::Absolute(label) => Ok(label),
            Self::InRoot(path, name) => Ok(ResourceLabel {
                package: ResourcePackage {
                    root: from.ok_or(LabelError::MissingPackage)?.root.clone(),
                    path,
                },
                name,
            }),
            Self::Local(name) => Ok(from.ok_or(LabelError::MissingPackage)?.label(name)),
        }
    }
}

/// The declaration determines the kind, even when the target has another name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceKind {
    /// Callable tool family.
    Tool,
    /// Scoped command.
    Command,
    /// Literal reference text.
    Manual,
    /// Structural contract.
    Schema,
    /// Presentation of checked evidence.
    View,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_sections_are_separate_from_labels_and_accept_no_arguments() {
        let whole = r#"{"label":"@acme//tools:read"}"#;
        let selection: ManualSelection = serde_json::from_str(whole).unwrap();
        assert_eq!(selection.section, None);
        assert_eq!(serde_json::to_string(&selection).unwrap(), whole);
        for invalid in [
            r#"{"label":":read"}"#,
            r#"{"label":"@acme//tools:read#intro"}"#,
            r#"{"label":"@acme//tools:read","section":"../file"}"#,
            r#"{"label":"@acme//tools:read","arguments":{}}"#,
        ] {
            assert!(serde_json::from_str::<ManualSelection>(invalid).is_err());
        }
    }

    #[test]
    fn only_absolute_labels_round_trip_as_identities() {
        let spelling = "@acme//src/tools-v2:advanced_help3";
        let label = spelling.parse::<ResourceLabel>().unwrap();
        assert_eq!(label.to_string(), spelling);
        let json = serde_json::to_string(&label).unwrap();
        assert_eq!(json, format!(r#""{spelling}""#));
        assert_eq!(serde_json::from_str::<ResourceLabel>(&json).unwrap(), label);
        for (short, expected) in [
            (":a", "@acme//src/tools-v2:a"),
            ("//other:a", "@acme//other:a"),
            ("@user//other:a", "@user//other:a"),
        ] {
            let reference = short.parse::<ResourceRef>().unwrap();
            if !short.starts_with('@') {
                assert_eq!(
                    reference.clone().expand(None),
                    Err(LabelError::MissingPackage)
                );
                assert!(serde_json::from_str::<ResourceLabel>(&format!(r#""{short}""#)).is_err());
            }
            assert_eq!(
                reference.expand(Some(&label.package)).unwrap().to_string(),
                expected
            );
        }
    }

    #[test]
    fn reject_unmapped_names_paths_and_delimiters_at_every_boundary() {
        for value in [
            "",
            "read",
            "@root//pkg",
            "root//pkg:t",
            "@//pkg:t",
            "//:t",
            "@root//:t",
            "@root///pkg:t",
            "//pkg/:t",
            "//a//b:t",
            "///a:t",
            "./pkg:t",
            "/pkg:t",
            "pkg:t",
            ":",
            "::a",
            ":a:b",
            ":a/b",
            ":a.matches",
            ":a#section",
            ":a\n",
            ":a%3ab",
            "//../pkg:t",
            "//a/./b:t",
            "//a%2fb:t",
            r"//a\b:t",
            "@root/a//pkg:t",
            "@é//pkg:t",
            "@Root//pkg:t",
            "//1a:t",
            ":_a",
            ":-a",
            ":aB",
            ":é",
        ] {
            assert!(value.parse::<ResourceRef>().is_err(), "{value:?}");
            assert!(serde_json::from_value::<ResourceRef>(value.into()).is_err());
        }
        assert!(serde_json::from_str::<PackagePath>(r#""a/../b""#).is_err());
        assert!(serde_json::from_str::<ResourceRoot>(r#""@user""#).is_err());
        assert!(serde_json::from_str::<ResourceName>(r#""a:b""#).is_err());
    }
}
