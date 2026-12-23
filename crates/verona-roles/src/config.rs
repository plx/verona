//! Roles, provider preferences and provider priority from configuration.
//!
//! Owned by #78: Load roles, preferences, and provider priority from config.
//!
//! The role system reads two top-level sections of the layered
//! configuration that `verona-config` loads:
//!
//! ```toml
//! # One table per role, each a `RoleDef`.
//! [roles.reviewer]
//! description = "Reviews a diff before it is committed."
//! kind = "llm"
//! fallback = "main"
//! requirements = { tools = true, min_context = 64000 }
//! params = { max_output_tokens = 8192 }
//!
//! # The order in which providers are tried: globally, and per role.
//! [providers.priority]
//! global = ["anthropic", "openai"]
//! roles = { classifier = ["openai", "anthropic"] }
//!
//! # One table per provider, each a `ProviderPreferences`.
//! [providers.anthropic]
//! default = { model = "claude-haiku-4-5" }
//!
//! [providers.anthropic.roles.reviewer]
//! model = "claude-opus-5-5"
//! effort = "high"
//!
//! # What the provider may do with the user's data, a `DataPolicy`.
//! [providers.anthropic.data_policy]
//! retention = "zero"
//! ```
//!
//! Inside the `providers` section the key `priority` is reserved, so no
//! provider can be named `priority`. Every other key names a provider.
//!
//! # Layers
//!
//! [`load_roles`] reads the configuration after `verona-config` has merged
//! its layers (built-in, user, project, local, environment, flags), so the
//! usual merge rules apply: tables merge key by key and anything else,
//! arrays included, is replaced whole. A project can therefore change one
//! field of a built-in role, such as its fallback, without restating the
//! rest, and a priority list in a higher layer replaces the lower one. Note
//! that a preference merges too: a project that sets only `effort` for a role
//! keeps the model a lower layer chose.
//!
//! Configuration has no way to remove a key a lower layer set. A role cannot
//! drop a built-in fallback, only point it somewhere else.
//!
//! The built-in roles (#77) are an ordinary configuration layer, passed to
//! `verona_config::load::Loader::defaults`, so they load through this same
//! path.
//!
//! # Validation
//!
//! Errors stop loading and name the key at fault and the file and line that
//! set it:
//!
//! - a section, role or preference whose contents do not match the schema,
//!   such as an unknown field or an effort level that does not exist;
//! - a fallback to a role that is not defined;
//! - a cycle of fallbacks;
//! - a data policy that the project file or the checkout-local file makes less
//!   strict than the host's layers do (#1258).
//!
//! Some references are suspicious but harmless to resolution, and might be
//! meant for a role that only some projects define. They produce a
//! [`RolesWarning`] instead:
//!
//! - a provider preference or a role priority for a role that is not
//!   defined;
//! - a priority list that names a provider with no preferences.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use verona_config::layer::{KeyPath, Source};
use verona_config::load::{Config, ConfigError};
use verona_config::schema::{PROVIDERS, ROLES};
use verona_types::{ProviderId, RoleId, escape::Escaped};

use crate::prefs::{DataPolicy, ProviderPreferences, ProviderPriority};
use crate::resolve::ResolverInput;
use crate::role::RoleDef;

pub use crate::defaults::PRIORITY_KEY;

/// The contents of the `roles` section: every role by name.
pub type RolesSection = BTreeMap<RoleId, RoleDef>;

/// The contents of the `providers` section.
///
/// Deserializes from a table whose `priority` key is a [`ProviderPriority`]
/// and whose every other key names a provider and holds its
/// [`ProviderPreferences`].
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ProvidersSection {
    /// The order in which providers are tried.
    pub priority: ProviderPriority,
    /// Each provider's preferences, by provider id.
    #[serde(flatten)]
    pub providers: BTreeMap<ProviderId, ProviderPreferences>,
}

impl<'de> Deserialize<'de> for ProvidersSection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SectionVisitor;

        impl<'de> Visitor<'de> for SectionVisitor {
            type Value = ProvidersSection;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a table of providers, with an optional `priority` table")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut section = ProvidersSection::default();
                while let Some(key) = map.next_key::<String>()? {
                    if key == PRIORITY_KEY {
                        section.priority = map.next_value()?;
                    } else {
                        let prefs = map.next_value()?;
                        section.providers.insert(ProviderId::new(key), prefs);
                    }
                }
                Ok(section)
            }
        }

        deserializer.deserialize_map(SectionVisitor)
    }
}

/// Roles and preferences read from configuration.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RolesConfig {
    /// The resolver's input, merged across every layer. Its session
    /// overrides are empty: those are set at runtime, not in configuration.
    pub input: ResolverInput,
    /// References that look wrong but do not stop loading.
    pub warnings: Vec<RolesWarning>,
}

/// Reads the `roles` and `providers` sections of a merged configuration into
/// the resolver's input, and checks the references between them.
///
/// A missing section is empty.
///
/// # Errors
///
/// [`RolesConfigError::Config`] when a section does not match its schema,
/// [`RolesConfigError::UnknownFallback`] when a role falls back to a role
/// that is not defined, [`RolesConfigError::FallbackCycle`] when fallbacks
/// form a cycle, and [`RolesConfigError::LooserDataPolicy`] when a checkout
/// loosens a data policy. Each names the key at fault and where it was set.
pub fn load_roles(config: &Config) -> Result<RolesConfig, RolesConfigError> {
    let roles: RolesSection = config.section(&ROLES)?.unwrap_or_default();
    let providers: ProvidersSection = config.section(&PROVIDERS)?.unwrap_or_default();

    check_fallbacks(config, &roles)?;
    check_data_policies(config, &providers)?;
    let warnings = check_references(config, &roles, &providers);

    Ok(RolesConfig {
        input: ResolverInput {
            roles,
            providers: providers.providers,
            priority: providers.priority,
            overrides: BTreeMap::new(),
        },
        warnings,
    })
}

/// Why roles could not be read from configuration.
#[derive(Debug, thiserror::Error)]
pub enum RolesConfigError {
    /// A section could not be read, such as a role with an unknown field.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A role falls back to a role that is not defined. The key at fault is
    /// `roles.<role>.fallback`. The error leaves out the name that is set
    /// there: a `-c` argument or a variable that is not valid TOML is one
    /// string, which can also hold the role's `params`.
    #[error(
        "{}key `{}`: role `{}` falls back to a role that is not defined",
        at_prefix(at.as_ref()),
        fallback_key(role),
        Escaped::line(role)
    )]
    UnknownFallback {
        /// The role whose fallback is wrong.
        role: RoleId,
        /// Where the fallback was set, when it is known.
        at: Option<Source>,
    },
    /// Following fallbacks leads back to a role already passed. The key at
    /// fault is the fallback of the cycle's last role, which closes it.
    #[error(
        "{}key `{}`: role fallbacks form a cycle: {}",
        at_prefix(at.as_ref()),
        cycle_key(cycle),
        cycle_text(cycle)
    )]
    FallbackCycle {
        /// The roles in the cycle, in fallback order, starting from the
        /// smallest id. The last falls back to the first.
        cycle: Vec<RoleId>,
        /// Where the closing fallback was set, when it is known.
        at: Option<Source>,
    },
    /// The project file or the checkout-local file allows a model that the
    /// data policy of the host's layers rules out.
    #[error(
        "{}key `{key}`: a project can only make the data policy stricter; \
         set this in your user or personal configuration file",
        at_prefix(at.as_ref())
    )]
    LooserDataPolicy {
        /// The key that allows it.
        key: KeyPath,
        /// Where it was set, when it is known.
        at: Option<Source>,
    },
}

impl RolesConfigError {
    /// The key at fault, when the error names one.
    #[must_use]
    pub fn key(&self) -> Option<KeyPath> {
        match self {
            Self::Config(ConfigError::Invalid { key, .. }) | Self::LooserDataPolicy { key, .. } => {
                Some(key.clone())
            }
            Self::UnknownFallback { role, .. } => Some(fallback_key(role)),
            Self::FallbackCycle { cycle, .. } => Some(cycle_key(cycle)),
            Self::Config(_) => None,
        }
    }

    /// Where the faulty value was set, when it is known. Not
    /// [`std::error::Error::source`], which gives the underlying error.
    #[must_use]
    pub fn location(&self) -> Option<&Source> {
        match self {
            Self::Config(ConfigError::Invalid { at, .. })
            | Self::UnknownFallback { at, .. }
            | Self::FallbackCycle { at, .. }
            | Self::LooserDataPolicy { at, .. } => at.as_ref(),
            Self::Config(_) => None,
        }
    }
}

/// A reference in the role configuration that looks wrong but does not stop
/// loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolesWarning {
    /// What looks wrong.
    pub kind: RolesWarningKind,
    /// The key that holds the reference.
    pub key: KeyPath,
    /// Where the key was set, when it is known.
    pub at: Option<Source>,
}

/// The kinds of [`RolesWarning`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolesWarningKind {
    /// A provider states a preference for a role that is not defined.
    PreferenceForUnknownRole {
        /// The provider.
        provider: ProviderId,
        /// The undefined role.
        role: RoleId,
    },
    /// A priority order is set for a role that is not defined.
    PriorityForUnknownRole {
        /// The undefined role.
        role: RoleId,
    },
    /// A priority order names a provider that has no preferences, so the
    /// resolver will always skip it.
    PriorityForUnknownProvider {
        /// The provider.
        provider: ProviderId,
    },
}

impl fmt::Display for RolesWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}key `{}`: ", at_prefix(self.at.as_ref()), self.key)?;
        match &self.kind {
            RolesWarningKind::PreferenceForUnknownRole { provider, role } => write!(
                f,
                "provider `{provider}` has a preference for `{role}`, which is not a defined role"
            ),
            RolesWarningKind::PriorityForUnknownRole { role } => {
                write!(
                    f,
                    "priority order for `{role}`, which is not a defined role"
                )
            }
            RolesWarningKind::PriorityForUnknownProvider { provider } => write!(
                f,
                "priority order names provider `{provider}`, which has no preferences"
            ),
        }
    }
}

/// Renders an optional source as an error-message prefix.
fn at_prefix(at: Option<&Source>) -> String {
    at.map_or_default(|at| format!("{at}: "))
}

/// Renders a fallback cycle as `a -> b -> a`, on one line.
fn cycle_text(cycle: &[RoleId]) -> String {
    let mut parts: Vec<&str> = cycle.iter().map(RoleId::as_str).collect();
    if let Some(first) = cycle.first() {
        parts.push(first.as_str());
    }
    Escaped::line(parts.join(" -> ")).to_string()
}

fn role_key(role: &RoleId) -> KeyPath {
    ROLES.key([role.as_str()])
}

fn fallback_key(role: &RoleId) -> KeyPath {
    role_key(role).child("fallback")
}

/// The key of the fallback that closes a cycle: that of its last role.
fn cycle_key(cycle: &[RoleId]) -> KeyPath {
    cycle.last().map_or_else(|| ROLES.path(), fallback_key)
}

/// Where `key` was set, without the text of a `-c` argument, which can also
/// hold a role's `params`.
fn locate(config: &Config, key: &KeyPath) -> Option<Source> {
    config.locate(key).map(Source::without_override_value)
}

/// Checks that every fallback names a defined role and that no chain of
/// fallbacks loops. Roles are checked in name order, so the same
/// configuration always reports the same error.
fn check_fallbacks(config: &Config, roles: &RolesSection) -> Result<(), RolesConfigError> {
    for (role, def) in roles {
        if let Some(fallback) = &def.fallback
            && !roles.contains_key(fallback)
        {
            return Err(RolesConfigError::UnknownFallback {
                role: role.clone(),
                at: locate(config, &fallback_key(role)),
            });
        }
    }

    // Every fallback now names a defined role, so each chain either ends or
    // loops. Roles already known to reach the end are not walked again.
    let mut ends = BTreeSet::new();
    for start in roles.keys() {
        let mut chain: Vec<&RoleId> = Vec::new();
        let mut current = start;
        loop {
            if ends.contains(current) {
                break;
            }
            if let Some(at) = chain.iter().position(|seen| *seen == current) {
                let mut cycle: Vec<RoleId> = chain[at..].iter().map(|&r| r.clone()).collect();
                // Start the cycle at its smallest role, so the report does
                // not depend on where the walk entered it.
                let smallest = cycle
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, role)| *role)
                    .map_or(0, |(i, _)| i);
                cycle.rotate_left(smallest);
                return Err(RolesConfigError::FallbackCycle {
                    at: locate(config, &cycle_key(&cycle)),
                    cycle,
                });
            }
            chain.push(current);
            match roles.get(current).and_then(|def| def.fallback.as_ref()) {
                Some(next) => current = next,
                None => break,
            }
        }
        ends.extend(chain.into_iter().cloned());
    }
    Ok(())
}

/// Checks that the merged data policy of each provider rules out at least what
/// the host's own layers rule out, so that a checkout can only make it
/// stricter. A host layer above the project file, such as the personal one,
/// still wins over it.
fn check_data_policies(
    config: &Config,
    providers: &ProvidersSection,
) -> Result<(), RolesConfigError> {
    /// The part of a provider's table to compare. A checkout may complete a
    /// role preference that the host's layers leave partial, so the host's
    /// view of the rest need not be valid.
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct HostPolicy {
        data_policy: DataPolicy,
    }

    let host: BTreeMap<ProviderId, HostPolicy> = config
        .host_settings()?
        .section(&PROVIDERS)?
        .unwrap_or_default();
    for (id, prefs) in &providers.providers {
        if let Some(host) = host.get(id)
            && let Some(name) = prefs.data_policy.looser_key(&host.data_policy)
        {
            let key = DataPolicy::key(id, name);
            return Err(RolesConfigError::LooserDataPolicy {
                at: locate(config, &key),
                key,
            });
        }
    }
    Ok(())
}

/// Lists references to roles and providers that are not defined.
fn check_references(
    config: &Config,
    roles: &RolesSection,
    providers: &ProvidersSection,
) -> Vec<RolesWarning> {
    let mut warnings = Vec::new();
    let mut warn = |kind, key: KeyPath| {
        warnings.push(RolesWarning {
            kind,
            at: locate(config, &key),
            key,
        });
    };
    let providers_key = PROVIDERS.path();
    let priority_key = providers_key.child(PRIORITY_KEY);

    for (provider, prefs) in &providers.providers {
        for role in prefs.roles.keys() {
            if !roles.contains_key(role) {
                warn(
                    RolesWarningKind::PreferenceForUnknownRole {
                        provider: provider.clone(),
                        role: role.clone(),
                    },
                    providers_key
                        .child(provider.as_str())
                        .child("roles")
                        .child(role.as_str()),
                );
            }
        }
    }

    let mut check_order = |order: &[ProviderId], key: &KeyPath| {
        let mut named = BTreeSet::new();
        for provider in order {
            if !providers.providers.contains_key(provider) && named.insert(provider) {
                warn(
                    RolesWarningKind::PriorityForUnknownProvider {
                        provider: provider.clone(),
                    },
                    key.clone(),
                );
            }
        }
    };
    check_order(&providers.priority.global, &priority_key.child("global"));
    for (role, order) in &providers.priority.roles {
        let key = priority_key.child("roles").child(role.as_str());
        check_order(order, &key);
    }

    for role in providers.priority.roles.keys() {
        if !roles.contains_key(role) {
            warn(
                RolesWarningKind::PriorityForUnknownRole { role: role.clone() },
                priority_key.child("roles").child(role.as_str()),
            );
        }
    }

    warnings
}

#[cfg(test)]
mod tests {
    use verona_config::layer::{Layer, LayerData};
    use verona_types::{ModelId, ReasoningEffort};

    use super::*;
    use crate::prefs::RetentionPolicy;

    fn layer(layer: Layer, name: &str, text: &str) -> LayerData {
        LayerData::from_toml(layer, name, text).expect("test TOML parses")
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "setup failures panic, so they are not mistaken for the error under test"
    )]
    fn load(layers: Vec<LayerData>) -> Result<RolesConfig, RolesConfigError> {
        let config = Config::from_layers(verona_config::schema::Schema::builtin(), layers)
            .expect("config merges");
        load_roles(&config)
    }

    #[test]
    fn empty_configuration_gives_empty_input() {
        let roles = load(Vec::new()).expect("loads");
        assert_eq!(roles, RolesConfig::default());
    }

    #[test]
    fn providers_section_separates_priority_from_providers() {
        let roles = load(vec![layer(
            Layer::User,
            "user.toml",
            r#"
            [roles.main]
            [providers.priority]
            global = ["anthropic"]
            [providers.anthropic.roles.main]
            model = "big"
            effort = "high"
            "#,
        )])
        .expect("loads");
        assert_eq!(roles.input.priority.global, [ProviderId::from("anthropic")]);
        assert_eq!(roles.input.providers.len(), 1);
        let pref =
            &roles.input.providers[&ProviderId::from("anthropic")].roles[&RoleId::from("main")];
        assert_eq!(pref.model, ModelId::from("big"));
        assert_eq!(pref.effort, Some(ReasoningEffort::High));
        assert!(roles.warnings.is_empty(), "{:?}", roles.warnings);
    }

    #[test]
    fn fallback_cycle_is_reported_from_its_smallest_role() {
        let err = load(vec![layer(
            Layer::Project,
            "project.toml",
            r#"
            [roles.c]
            fallback = "a"
            [roles.a]
            fallback = "b"
            [roles.b]
            fallback = "c"
            [roles.d]
            fallback = "a"
            "#,
        )])
        .expect_err("cycle");
        let RolesConfigError::FallbackCycle { cycle, .. } = &err else {
            panic!("expected a cycle, got {err}");
        };
        assert_eq!(cycle, &[RoleId::from("a"), "b".into(), "c".into()]);
        assert_eq!(err.key(), Some(ROLES.key(["c", "fallback"])));
        assert!(err.to_string().contains("a -> b -> c -> a"), "{err}");
    }

    #[test]
    fn self_fallback_is_a_cycle() {
        let err = load(vec![layer(
            Layer::User,
            "user.toml",
            "[roles.main]\nfallback = \"main\"\n",
        )])
        .expect_err("cycle");
        assert!(matches!(
            &err,
            RolesConfigError::FallbackCycle { cycle, .. } if cycle == &[RoleId::from("main")]
        ));
    }

    #[test]
    fn suspicious_references_warn() {
        let roles = load(vec![layer(
            Layer::User,
            "user.toml",
            r#"
            [roles.main]
            [providers.priority]
            global = ["anthropic", "antropic", "antropic"]
            roles = { reviewer = ["anthropic"] }
            [providers.anthropic.roles.reviewer]
            model = "big"
            "#,
        )])
        .expect("warnings do not stop loading");
        let kinds: Vec<_> = roles.warnings.iter().map(|w| w.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                RolesWarningKind::PreferenceForUnknownRole {
                    provider: "anthropic".into(),
                    role: "reviewer".into(),
                },
                RolesWarningKind::PriorityForUnknownProvider {
                    provider: "antropic".into(),
                },
                RolesWarningKind::PriorityForUnknownRole {
                    role: "reviewer".into(),
                },
            ]
        );
        assert_eq!(roles.warnings[1].key, PROVIDERS.key(["priority", "global"]));
    }

    fn policy(at: Layer, text: &str) -> LayerData {
        let text = format!("[providers.anthropic.data_policy]\n{text}");
        layer(at, &format!("{at}.toml"), &text)
    }

    #[test]
    fn a_checkout_can_only_make_the_data_policy_stricter() {
        const ZERO: &str = "retention = 'zero'";
        const STANDARD: &str = "retention = 'standard'";
        const ONE: &str = "retention = 'zero'\nzero_retention_models = ['a']";
        const TWO: &str = "zero_retention_models = ['a', 'b']";
        for checkout in [Layer::Project, Layer::Local] {
            for (host, project) in [(None, ZERO), (Some(STANDARD), ZERO), (Some(ONE), ZERO)] {
                let mut layers = vec![policy(checkout, project)];
                layers.extend(host.map(|text| policy(Layer::User, text)));
                let roles = load(layers).expect("a stricter policy loads");
                let provider = &roles.input.providers[&ProviderId::from("anthropic")];
                assert_eq!(provider.data_policy.retention, RetentionPolicy::Zero);
            }
            for (host, project, name) in [
                (ZERO, STANDARD, "retention"),
                (ONE, STANDARD, "retention"),
                (ZERO, TWO, "zero_retention_models"),
                (ONE, TWO, "zero_retention_models"),
            ] {
                let err = load(vec![policy(Layer::User, host), policy(checkout, project)])
                    .expect_err("a looser policy is an error");
                assert!(
                    matches!(err, RolesConfigError::LooserDataPolicy { .. }),
                    "{err}"
                );
                let key = PROVIDERS.key(["anthropic", "data_policy", name]);
                assert_eq!(err.key(), Some(key));
                assert_eq!(err.location().map(|at| at.layer), Some(checkout));
                assert!(
                    err.to_string().starts_with(&format!(
                        "{checkout}.toml:2:1 ({checkout} layer): key \
                         `providers.anthropic.data_policy.{name}`: "
                    )),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn the_users_own_layers_can_loosen_the_data_policy() {
        // A personal file overrides the user file for one project, and also
        // overrides that project's own file.
        for (lower, higher) in [
            (Layer::User, Layer::Personal),
            (Layer::Project, Layer::Personal),
            (Layer::Project, Layer::Flags),
        ] {
            let roles = load(vec![
                policy(lower, "retention = 'zero'"),
                policy(higher, "retention = 'standard'"),
            ])
            .expect("loads");
            let provider = &roles.input.providers[&ProviderId::from("anthropic")];
            assert_eq!(provider.data_policy, DataPolicy::default());
        }
    }

    #[test]
    fn an_unknown_retention_policy_names_its_key_and_file() {
        for at in [Layer::User, Layer::Project] {
            let err = load(vec![policy(at, "retention = 'none'")]).expect_err("unknown value");
            assert_eq!(
                err.key(),
                Some(PROVIDERS.key(["anthropic", "data_policy", "retention"]))
            );
            assert_eq!(err.location().map(|source| source.layer), Some(at));
        }
    }

    #[test]
    fn a_project_can_complete_a_preference_that_the_host_leaves_partial() {
        let roles = load(vec![
            layer(
                Layer::User,
                "user.toml",
                "[roles.main]\n[providers.acme.roles.main]\neffort = 'low'\n",
            ),
            layer(
                Layer::Project,
                "project.toml",
                "[providers.acme.roles.main]\nmodel = 'm'\n",
            ),
        ])
        .expect("the host view is not read as a whole");
        assert_eq!(roles.input.providers.len(), 1);
    }

    #[test]
    fn provider_named_priority_must_be_a_priority_table() {
        let err = load(vec![layer(
            Layer::User,
            "user.toml",
            "[providers.priority]\ndefault = { model = \"x\" }\n",
        )])
        .expect_err("priority is reserved");
        assert_eq!(err.key(), Some(PROVIDERS.key(["priority", "default"])));
    }
}
