//! Per-provider role preferences, provider priority and session overrides.
//!
//! Owned by #56: Role schema and runtime resolver.
//!
//! For each provider, preferences say which model serves each role, at what
//! effort and with which parameters. A provider may also give a default for
//! roles it does not list. The provider priority order decides which
//! provider's preference is tried first, globally or for one role. Session
//! overrides pin a role to a provider and model at runtime.
//!
//! # Data policy
//!
//! A provider's [`DataPolicy`] states what the provider may do with the user's
//! data (#1258). The resolver chooses no model that the policy rules out. The
//! policy has one property, how long the provider keeps data. Another one,
//! such as use for training or the region of processing, would be a field of
//! [`DataPolicy`] with its own line in [`DataPolicy::looser_key`] and its own
//! [`SkipReason`](crate::resolve::SkipReason).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use verona_config::layer::KeyPath;
use verona_config::schema::PROVIDERS;
use verona_types::{ModelId, ProviderId, ReasoningEffort, RoleId};

/// A request parameter value, such as a temperature or an output limit.
///
/// Values are kept as data: the resolver merges them by key and the provider
/// adapter interprets them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

/// Leaves out the value, which can be a token. Every type that holds [`Params`]
/// shows only the parameters' names.
impl fmt::Debug for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParamValue").finish_non_exhaustive()
    }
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
    pub effort: Option<ReasoningEffort>,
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
    /// The model to use instead, at the same effort and with the same
    /// parameters, when the provider's [`DataPolicy`] rules out `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_substitute: Option<ModelId>,
    /// The reasoning effort to request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
    /// Request parameters for this provider and role.
    #[serde(default, skip_serializing_if = "Params::is_empty")]
    pub params: Params,
}

impl RolePreference {
    /// Creates a preference for a model with no effort or parameters.
    pub fn new(model: impl Into<ModelId>) -> Self {
        Self {
            model: model.into(),
            policy_substitute: None,
            effort: None,
            params: Params::new(),
        }
    }
}

/// How long a provider keeps the prompts and output of the user's
/// organization.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RetentionPolicy {
    /// As long as the provider's standard terms say. Every model is allowed.
    #[default]
    Standard,
    /// The organization has zero data retention. A model that the provider
    /// serves only with retention is ruled out, and so is a model without a
    /// record in [`Catalog::data_retention`].
    ///
    /// [`Catalog::data_retention`]: verona_catalog::model::Catalog::data_retention
    Zero,
}

/// What a provider may do with the data of the user's organization.
///
/// A project can only make the policy of the user's own layers stricter, which
/// [`load_roles`](crate::config::load_roles) checks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DataPolicy {
    /// How long the provider keeps prompts and output.
    pub retention: RetentionPolicy,
    /// Models that the provider serves to this organization with zero data
    /// retention, whatever the catalog records, because the provider has
    /// approved it. Each is named by its id. An alias of the catalog approves
    /// nothing.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub zero_retention_models: BTreeSet<ModelId>,
}

impl DataPolicy {
    /// The key of the policy's table inside a provider's table.
    const TABLE: &str = "data_policy";
    /// The key of [`Self::retention`].
    pub const RETENTION: &str = "retention";
    /// The key of [`Self::zero_retention_models`].
    pub const ZERO_RETENTION_MODELS: &str = "zero_retention_models";

    /// The configuration key `name` of the policy for `provider`, such as
    /// `providers.anthropic.data_policy.retention`.
    #[must_use]
    pub fn key(provider: &ProviderId, name: &str) -> KeyPath {
        PROVIDERS.key([provider.as_str(), Self::TABLE, name])
    }

    /// Whether nothing is ruled out.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the policy allows a model that the provider serves with
    /// `retention`, or that has no record of it.
    #[must_use]
    pub fn allows_retention(&self, model: &ModelId, retention: Option<Duration>) -> bool {
        match self.retention {
            RetentionPolicy::Standard => true,
            RetentionPolicy::Zero => {
                retention == Some(Duration::ZERO) || self.zero_retention_models.contains(model)
            }
        }
    }

    /// The key in this policy that allows a model which `host` rules out, or
    /// `None` when this policy is at least as strict.
    #[must_use]
    pub fn looser_key(&self, host: &Self) -> Option<&'static str> {
        if self.retention < host.retention {
            Some(Self::RETENTION)
        } else if host.retention == RetentionPolicy::Zero
            && !self
                .zero_retention_models
                .is_subset(&host.zero_retention_models)
        {
            Some(Self::ZERO_RETENTION_MODELS)
        } else {
            None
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
    /// What the provider may do with the user's data.
    #[serde(skip_serializing_if = "DataPolicy::is_default")]
    pub data_policy: DataPolicy,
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
    pub effort: Option<ReasoningEffort>,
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
        assert_eq!(main.effort, Some(ReasoningEffort::Xhigh));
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
    fn only_a_policy_that_allows_another_model_is_looser() {
        let policy = |text: &str| toml::from_str::<DataPolicy>(text).expect("policy parses");
        let standard = policy("");
        let zero = policy("retention = 'zero'");
        let one = policy("retention = 'zero'\nzero_retention_models = ['a']");
        let two = policy("retention = 'zero'\nzero_retention_models = ['a', 'b']");
        for (project, host, expected) in [
            (&standard, &standard, None),
            (&zero, &standard, None),
            // The host allows every model, so an exception allows no more.
            (&two, &standard, None),
            (&one, &two, None),
            (&zero, &two, None),
            (&standard, &zero, Some("retention")),
            (&standard, &two, Some("retention")),
            (&one, &zero, Some("zero_retention_models")),
            (&two, &one, Some("zero_retention_models")),
        ] {
            assert_eq!(
                project.looser_key(host),
                expected,
                "{project:?} over {host:?}"
            );
        }
    }

    #[test]
    fn an_unknown_data_policy_is_rejected() {
        for text in [
            "data_policy = { retention = 'none' }",
            "data_policy = { retention = 0 }",
            "data_policy = { training = 'never' }",
        ] {
            assert!(
                toml::from_str::<ProviderPreferences>(text).is_err(),
                "{text}"
            );
        }
        // Preferences without a policy keep their serialized form.
        let plain = toml::to_string(&ProviderPreferences::default()).expect("serializes");
        assert_eq!(plain, "");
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
