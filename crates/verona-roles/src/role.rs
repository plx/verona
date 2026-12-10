//! Role definitions: what a role is for and what a model needs to serve it.
//!
//! Owned by #56: Role schema and runtime resolver.
//!
//! A role is named by a free-form [`RoleId`]. There is no fixed list of roles:
//! the built-in ones ship as data, and users and projects add their own in
//! config. `main` is only a convention used by the default data.

use std::borrow::Borrow;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::prefs::Params;

/// The name of a role, such as `main`, `summarizer` or a user's own `reviewer`.
///
/// Any string is a valid role id. The resolver treats ids as opaque and
/// compares them exactly.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoleId(String);

impl RoleId {
    /// Creates a role id from any string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RoleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for RoleId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

impl From<String> for RoleId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl AsRef<str> for RoleId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for RoleId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// What kind of model serves a role.
///
/// The same enum describes models in a [`ModelCatalog`](crate::resolve::ModelCatalog),
/// so the resolver can check that a role's model is of the right kind.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RoleKind {
    /// A language model that takes a conversation and produces content.
    #[default]
    Llm,
    /// A decision model that answers a structured question.
    Decision,
}

impl fmt::Display for RoleKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Llm => "llm",
            Self::Decision => "decision",
        })
    }
}

/// What a model must support to serve a role.
///
/// Every field defaults to "not required", so an empty table asks for
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleRequirements {
    /// The model must support tool calls.
    pub tools: bool,
    /// The model must accept image input.
    pub vision: bool,
    /// The model must support extended reasoning.
    pub reasoning: bool,
    /// The model's context window must hold at least this many tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_context: Option<u64>,
}

impl RoleRequirements {
    /// Returns true when nothing is required.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Combines two sets of requirements: a model must meet both.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        Self {
            tools: self.tools || other.tools,
            vision: self.vision || other.vision,
            reasoning: self.reasoning || other.reasoning,
            min_context: match (self.min_context, other.min_context) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
        }
    }
}

impl fmt::Display for RoleRequirements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if self.tools {
            parts.push("tools".to_owned());
        }
        if self.vision {
            parts.push("vision".to_owned());
        }
        if self.reasoning {
            parts.push("reasoning".to_owned());
        }
        if let Some(min) = self.min_context {
            parts.push(format!("context >= {min}"));
        }
        if parts.is_empty() {
            f.write_str("none")
        } else {
            f.write_str(&parts.join(", "))
        }
    }
}

/// The definition of one role.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleDef {
    /// What the role is for, in a sentence a person can read.
    pub description: String,
    /// What kind of model serves the role.
    pub kind: RoleKind,
    /// What the serving model must support.
    pub requirements: RoleRequirements,
    /// The role to try when no provider can serve this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<RoleId>,
    /// Default request parameters for the role, such as an output limit.
    ///
    /// Provider preferences and session overrides take precedence over these.
    #[serde(skip_serializing_if = "Params::is_empty")]
    pub params: Params,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_takes_the_stricter_of_each_requirement() {
        let a = RoleRequirements {
            tools: true,
            min_context: Some(100_000),
            ..RoleRequirements::default()
        };
        let b = RoleRequirements {
            vision: true,
            min_context: Some(200_000),
            ..RoleRequirements::default()
        };
        let both = a.union(&b);
        assert!(both.tools && both.vision && !both.reasoning);
        assert_eq!(both.min_context, Some(200_000));
        assert_eq!(a.union(&RoleRequirements::default()), a);
    }

    #[test]
    fn role_def_reads_from_toml_with_defaults() {
        let def: RoleDef = toml::from_str(
            r#"
            description = "Reviews a diff."
            fallback = "main"
            requirements = { tools = true, min_context = 64000 }
            params = { max_output_tokens = 4096 }
            "#,
        )
        .expect("role parses");
        assert_eq!(def.kind, RoleKind::Llm);
        assert_eq!(def.fallback, Some(RoleId::from("main")));
        assert!(def.requirements.tools);
        assert_eq!(def.requirements.min_context, Some(64_000));
        assert_eq!(def.params.len(), 1);
    }

    #[test]
    fn unknown_requirement_is_rejected() {
        let err = toml::from_str::<RoleDef>("requirements = { vison = true }");
        assert!(err.is_err());
    }
}
