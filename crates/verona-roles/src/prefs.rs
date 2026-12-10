//! Per-provider role preferences, provider priority and session overrides.
//!
//! Owned by #56: Role schema and runtime resolver.
//!
//! For each provider, preferences say which model serves each role, at what
//! effort and with which parameters. A provider may also give a default for
//! roles it does not list. The provider priority order decides which
//! provider's preference is tried first, globally or for one role. Session
//! overrides pin a role to a provider and model at runtime.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::role::RoleId;

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Creates an id from any string.
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            /// Returns the id as a string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(id: &str) -> Self {
                Self::new(id)
            }
        }

        impl From<String> for $name {
            fn from(id: String) -> Self {
                Self(id)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

string_id! {
    /// The name of a provider, such as `anthropic` or `openai`.
    ProviderId
}

string_id! {
    /// A model id as the provider names it, such as `claude-opus-5-5`.
    ModelId
}

/// How much reasoning effort to ask of a model.
///
/// The levels are the union of what current providers accept. A provider
/// adapter maps each level to the nearest one its API supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// No extended reasoning.
    None,
    /// The least reasoning a model offers while still reasoning.
    Minimal,
    /// Low effort: fast and cheap.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra-high effort for long-horizon work.
    Xhigh,
    /// The most effort a model offers.
    Max,
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        })
    }
}

/// A request parameter value, such as a temperature or an output limit.
///
/// Values are kept as data: the resolver merges them by key and the provider
/// adapter interprets them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamValue {
    /// A boolean.
    Bool(bool),
    /// A whole number.
    Integer(i64),
    /// A floating-point number.
    Float(f64),
    /// A string.
    String(String),
    /// A list of values.
    List(Vec<ParamValue>),
    /// A table of named values.
    Table(BTreeMap<String, ParamValue>),
}

/// Request parameters by name.
///
/// When parameter sets are layered, a later layer replaces an earlier one key
/// by key. A table value is replaced whole, not merged.
pub type Params = BTreeMap<String, ParamValue>;

/// The settings a resolution hands to the provider adapter.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The reasoning effort, when one was chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The merged request parameters.
    #[serde(skip_serializing_if = "Params::is_empty")]
    pub params: Params,
}

/// One provider's choice of model and settings for a role.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolePreference {
    /// The model that serves the role on this provider.
    pub model: ModelId,
    /// The reasoning effort to request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Request parameters for this provider and role.
    #[serde(default, skip_serializing_if = "Params::is_empty")]
    pub params: Params,
}

impl RolePreference {
    /// Creates a preference for a model with no effort or parameters.
    pub fn new(model: impl Into<ModelId>) -> Self {
        Self {
            model: model.into(),
            effort: None,
            params: Params::new(),
        }
    }
}

/// Where a provider's preference for a role came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceSource {
    /// The provider lists the role by name.
    Role,
    /// The provider's default for roles it does not list.
    ProviderDefault,
    /// A session override pins the role.
    SessionOverride,
}

impl fmt::Display for PreferenceSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Role => "role preference",
            Self::ProviderDefault => "provider default",
            Self::SessionOverride => "session override",
        })
    }
}

/// One provider's preferences for every role it serves.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderPreferences {
    /// Preferences for roles this provider names.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<RoleId, RolePreference>,
    /// The preference for any role not listed in `roles`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<RolePreference>,
}

impl ProviderPreferences {
    /// Returns this provider's preference for a role and where it came from.
    ///
    /// A preference that names the role wins over the provider's default.
    #[must_use]
    pub fn for_role(&self, role: &RoleId) -> Option<(&RolePreference, PreferenceSource)> {
        self.roles
            .get(role)
            .map(|pref| (pref, PreferenceSource::Role))
            .or_else(|| {
                self.default
                    .as_ref()
                    .map(|pref| (pref, PreferenceSource::ProviderDefault))
            })
    }
}

/// Where a role's provider priority order came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrioritySource {
    /// The global order.
    Global,
    /// An order set for this role.
    Role,
}

impl fmt::Display for PrioritySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Global => "global priority",
            Self::Role => "role priority",
        })
    }
}

/// The order in which providers are tried, globally and per role.
///
/// Only providers named in the order are tried. A provider that appears more
/// than once is tried at its first position.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderPriority {
    /// The order for roles without their own.
    pub global: Vec<ProviderId>,
    /// Orders that replace the global one for particular roles.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<RoleId, Vec<ProviderId>>,
}

impl ProviderPriority {
    /// Returns the order to use for a role and where it came from.
    #[must_use]
    pub fn for_role(&self, role: &RoleId) -> (&[ProviderId], PrioritySource) {
        match self.roles.get(role) {
            Some(order) => (order, PrioritySource::Role),
            None => (&self.global, PrioritySource::Global),
        }
    }
}

/// A runtime pin of one role to a provider and model.
///
/// When the pinned provider's own preference for the role names the same
/// model, its effort and parameters still apply, and the override's own
/// effort and parameters take precedence over them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionOverride {
    /// The provider to use.
    pub provider: ProviderId,
    /// The model to use.
    pub model: ModelId,
    /// The reasoning effort, replacing any from preferences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Parameters that take precedence over every other layer.
    #[serde(default, skip_serializing_if = "Params::is_empty")]
    pub params: Params,
}

impl SessionOverride {
    /// Pins a role to a provider and model with no other settings.
    pub fn new(provider: impl Into<ProviderId>, model: impl Into<ModelId>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            effort: None,
            params: Params::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_role_preference_wins_over_provider_default() {
        let prefs: ProviderPreferences = toml::from_str(
            r#"
            default = { model = "small" }
            [roles.main]
            model = "large"
            effort = "xhigh"
            "#,
        )
        .expect("preferences parse");

        let (main, source) = prefs.for_role(&RoleId::from("main")).expect("main");
        assert_eq!(main.model, ModelId::from("large"));
        assert_eq!(main.effort, Some(Effort::Xhigh));
        assert_eq!(source, PreferenceSource::Role);

        let (other, source) = prefs.for_role(&RoleId::from("title")).expect("default");
        assert_eq!(other.model, ModelId::from("small"));
        assert_eq!(source, PreferenceSource::ProviderDefault);

        assert!(
            ProviderPreferences::default()
                .for_role(&RoleId::from("main"))
                .is_none()
        );
    }

    #[test]
    fn role_priority_replaces_global_priority() {
        let priority: ProviderPriority = toml::from_str(
            r#"
            global = ["anthropic", "openai"]
            roles = { classifier = ["openai"] }
            "#,
        )
        .expect("priority parses");

        let (order, source) = priority.for_role(&RoleId::from("main"));
        assert_eq!(
            order,
            [ProviderId::from("anthropic"), ProviderId::from("openai")]
        );
        assert_eq!(source, PrioritySource::Global);

        let (order, source) = priority.for_role(&RoleId::from("classifier"));
        assert_eq!(order, [ProviderId::from("openai")]);
        assert_eq!(source, PrioritySource::Role);
    }

    #[test]
    fn param_values_keep_their_types() {
        let params: Params = toml::from_str(
            r#"
            max_output_tokens = 4096
            temperature = 0.2
            stream = true
            stop = ["END"]
            thinking = { budget = 1024 }
            "#,
        )
        .expect("params parse");
        assert_eq!(params["max_output_tokens"], ParamValue::Integer(4096));
        assert_eq!(params["temperature"], ParamValue::Float(0.2));
        assert_eq!(params["stream"], ParamValue::Bool(true));
        assert_eq!(
            params["stop"],
            ParamValue::List(vec![ParamValue::String("END".into())])
        );
        assert!(matches!(params["thinking"], ParamValue::Table(_)));
    }
}
