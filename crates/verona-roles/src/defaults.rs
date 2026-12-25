//! Built-in roles, provider preferences and provider priority, shipped as
//! data.
//!
//! Owned by #77: Built-in roles and provider preferences as data.
//!
//! Nothing about roles is hard-coded. The defaults live in
//! `defaults/roles.toml`, which is compiled into the crate and read as an
//! ordinary configuration layer: the built-in [`Layer::Default`] under the
//! user, project and local files. Hand [`builtin_table`] to
//! [`Loader::defaults`] and the defaults merge with everything else through
//! the same path as user configuration, so any key they set can be
//! overridden by writing it in a higher layer.
//!
//! The file uses the configuration shape the config sections expect:
//!
//! - `[roles.<role>]` is a [`RoleDef`](crate::role::RoleDef).
//! - `[providers.<provider>]` is a
//!   [`ProviderPreferences`](crate::prefs::ProviderPreferences).
//! - `[providers.priority]` is the
//!   [`ProviderPriority`](crate::prefs::ProviderPriority), so `priority` is
//!   not a provider name.
//!
//! The built-in roles are `main`, `child`, `compaction`, `utility`,
//! `summarizer`, `title` and `classifier`. Every model the preferences name
//! is in the bundled catalog snapshot (`verona_catalog::snapshot::bundled`),
//! is not deprecated, and meets its role's requirements, which this module's
//! tests check.
//!
//! [`Layer::Default`]: verona_config::layer::Layer::Default
//! [`Loader::defaults`]: verona_config::load::Loader::defaults

use toml::Table;

/// The built-in roles file, as TOML text.
pub const BUILTIN_TOML: &str = include_str!("../defaults/roles.toml");

/// The roles every Verona install defines, in the order the built-in file
/// lists them.
pub const BUILTIN_ROLES: &[&str] = &[
    "main",
    "child",
    "compaction",
    "utility",
    "summarizer",
    "title",
    "classifier",
];

/// The key inside the `providers` section that holds the provider priority
/// order rather than a provider's preferences.
pub const PRIORITY_KEY: &str = "priority";

/// Parses the built-in roles file into a configuration table, ready for
/// [`Loader::defaults`](verona_config::load::Loader::defaults).
///
/// The table holds the `roles` and `providers` sections.
///
/// # Errors
///
/// Returns an error only if the bundled file is not valid TOML, which the
/// crate's tests rule out.
pub fn builtin_table() -> Result<Table, toml::de::Error> {
    toml::from_str(BUILTIN_TOML)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    use toml::Value;
    use verona_catalog::anthropic::{EffortLevels, Reasoning};
    use verona_catalog::model::{Catalog, Modality, ModelKind};
    use verona_config::layer::Layer;
    use verona_config::load::{Config, Loader};
    use verona_config::schema::{PROVIDERS, ROLES};
    use verona_types::{ModelId, ProviderId, ReasoningEffort, RoleId};

    use super::*;
    use crate::prefs::{ProviderPreferences, ProviderPriority, RetentionPolicy};
    use crate::resolve::{ModelCatalog, ModelInfo, Resolver, ResolverInput};
    use crate::role::RoleDef;

    /// Reads the resolver's input from merged configuration, in the shape
    /// the module docs describe.
    fn resolver_input(config: &Config) -> ResolverInput {
        let roles: BTreeMap<RoleId, RoleDef> = config
            .section(&ROLES)
            .expect("roles section deserializes")
            .unwrap_or_default();
        let mut providers: Table = config
            .section(&PROVIDERS)
            .expect("providers section is a table")
            .unwrap_or_default();
        let priority = providers
            .remove(PRIORITY_KEY)
            .map_or_else(ProviderPriority::default, |value| {
                value.try_into().expect("priority deserializes")
            });
        let providers: BTreeMap<_, ProviderPreferences> = Value::Table(providers)
            .try_into()
            .expect("provider preferences deserialize");
        ResolverInput {
            roles,
            providers,
            priority,
            overrides: BTreeMap::new(),
        }
    }

    fn load(loader: &Loader) -> ResolverInput {
        resolver_input(&loader.load().expect("config loads"))
    }

    fn builtin_input() -> ResolverInput {
        load(&Loader::new().defaults(builtin_table().expect("built-in file parses")))
    }

    /// The bundled catalog in the shape the resolver reads.
    fn catalog_table(catalog: &Catalog) -> BTreeMap<(ProviderId, ModelId), ModelInfo> {
        catalog
            .models()
            .map(|model| {
                let info = ModelInfo {
                    kind: model.kind,
                    tools: model.features.tools,
                    vision: model.modalities.accepts(&Modality::Image),
                    reasoning: model.features.reasoning,
                    context_window: Some(model.context_window),
                };
                ((model.provider.clone(), model.id.clone()), info)
            })
            .collect()
    }

    fn bundled_catalog() -> Catalog {
        verona_catalog::snapshot::bundled().expect("bundled catalog loads")
    }

    fn providers(ids: &[&str]) -> BTreeSet<ProviderId> {
        ids.iter().copied().map(ProviderId::from).collect()
    }

    #[test]
    fn builtin_data_loads_through_the_config_loader() {
        let config = Loader::new()
            .defaults(builtin_table().expect("parses"))
            .load()
            .expect("loads");
        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
        let main = verona_config::layer::KeyPath::parse("roles.main.description").expect("key");
        assert_eq!(
            config
                .provenance(&main)
                .map(verona_config::load::Provenance::layer),
            Some(Layer::Default)
        );

        let input = resolver_input(&config);
        let names: BTreeSet<&str> = input.roles.keys().map(RoleId::as_str).collect();
        assert_eq!(names, BUILTIN_ROLES.iter().copied().collect());
        assert_eq!(
            input.priority.global,
            ["anthropic", "openai", "google"].map(ProviderId::from)
        );
        assert!(input.overrides.is_empty());
    }

    #[test]
    fn every_role_is_described_and_falls_back_to_a_defined_role() {
        let input = builtin_input();
        for (id, role) in &input.roles {
            assert!(!role.description.is_empty(), "{id} has no description");
            assert!(
                role.description.ends_with('.'),
                "{id}: {}",
                role.description
            );
            assert_eq!(role.kind, ModelKind::Llm, "{id}");
            match &role.fallback {
                Some(fallback) => {
                    assert!(input.roles.contains_key(fallback), "{id} -> {fallback}");
                }
                None => assert_eq!(id.as_str(), "main", "only main has no fallback"),
            }
        }
        // Every chain ends at `main` without a cycle.
        for id in input.roles.keys() {
            let mut seen = BTreeSet::new();
            let mut current = id;
            while let Some(next) = &input.roles[current].fallback {
                assert!(seen.insert(current), "cycle through {id}");
                current = next;
            }
            assert_eq!(current.as_str(), "main", "{id}");
        }
    }

    #[test]
    fn every_preference_names_a_current_catalog_model_that_meets_its_role() {
        let catalog = bundled_catalog();
        let input = builtin_input();
        assert!(!input.providers.is_empty());
        for (provider, prefs) in &input.providers {
            assert!(
                prefs.default.is_none(),
                "{provider} sets a default preference, which would bypass every fallback"
            );
            let named = prefs.roles.iter().flat_map(|(role_id, pref)| {
                let models = std::iter::once(&pref.model).chain(&pref.policy_substitute);
                models.map(move |model| (role_id, pref, model))
            });
            for (role_id, pref, named) in named {
                let role = input
                    .roles
                    .get(role_id)
                    .unwrap_or_else(|| panic!("{provider} prefers an undefined role {role_id}"));
                let model = catalog
                    .get(provider, named)
                    .unwrap_or_else(|| panic!("{provider}/{named} is not in the bundled catalog"));
                assert_eq!(
                    &model.id, named,
                    "{provider}/{named} is an alias; name the model by its id"
                );
                assert!(
                    !model.is_deprecated(),
                    "{provider}/{} is deprecated",
                    model.id
                );
                let info = catalog_table(&catalog)[&(provider.clone(), named.clone())];
                let unmet = info.unmet(role.kind, &role.requirements);
                assert!(
                    unmet.is_empty(),
                    "{provider}/{} for {role_id}: {unmet:?}",
                    model.id
                );
                if pref.effort.is_some() {
                    assert!(
                        model.features.reasoning,
                        "{provider}/{} has no effort",
                        model.id
                    );
                }
            }
        }
    }

    #[test]
    fn anthropic_roles_use_the_chosen_models_at_an_effort_each_accepts() {
        let input = builtin_input();
        let prefs = &input.providers[&ProviderId::from("anthropic")].roles;
        for (role, model, effort) in [
            ("main", "claude-opus-5-6", ReasoningEffort::High),
            ("child", "claude-sonnet-5-6", ReasoningEffort::Medium),
            ("compaction", "claude-sonnet-5-6", ReasoningEffort::Medium),
            ("utility", "claude-haiku-5-5", ReasoningEffort::Low),
            ("summarizer", "claude-haiku-5-5", ReasoningEffort::Low),
            ("title", "claude-haiku-5-5", ReasoningEffort::Low),
            ("classifier", "claude-haiku-5-5", ReasoningEffort::Low),
        ] {
            let pref = &prefs[&RoleId::from(role)];
            assert_eq!(pref.model.as_str(), model, "{role}");
            assert_eq!(pref.effort, Some(effort), "{role}");
            // The Messages adapter refuses an effort that the model lacks.
            let reasoning = Reasoning::for_model(model).expect("a capability entry");
            assert_eq!(reasoning.efforts, EffortLevels::All, "{role}: {model}");
            if let Some(substitute) = &pref.policy_substitute {
                let reasoning = Reasoning::for_model(substitute.as_str()).expect("an entry");
                assert_eq!(reasoning.efforts, EffortLevels::All, "{role}: {substitute}");
            }
        }
    }

    /// The bundled catalog, with its records of data retention.
    struct Recorded(Catalog);

    impl ModelCatalog for Recorded {
        fn model_info(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelInfo> {
            let key = (provider.clone(), model.clone());
            catalog_table(&self.0).get(&key).copied()
        }

        fn model_id(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelId> {
            self.0.get(provider, model).map(|found| found.id.clone())
        }

        fn data_retention(&self, provider: &ProviderId, model: &ModelId) -> Option<Duration> {
            self.0.data_retention(provider, model)
        }
    }

    #[test]
    fn anthropic_alone_serves_every_role_with_zero_data_retention() {
        let catalog = Recorded(bundled_catalog());
        let anthropic = ProviderId::from("anthropic");
        let available = BTreeSet::from([anthropic.clone()]);
        let mut input = builtin_input();
        let standard: BTreeMap<_, _> = input
            .roles
            .keys()
            .map(|role| {
                let choice = Resolver::new(&input, &available, &catalog).resolve(role);
                (role.clone(), choice.expect("served"))
            })
            .collect();
        input
            .providers
            .get_mut(&anthropic)
            .expect("Anthropic has preferences")
            .data_policy
            .retention = RetentionPolicy::Zero;
        let resolver = Resolver::new(&input, &available, &catalog);
        for (role, standard) in &standard {
            let zero = resolver
                .resolve(role)
                .unwrap_or_else(|err| panic!("{role}: {err}"));
            // Each role keeps its own preference, with its effort.
            assert_eq!(&zero.served_by, role);
            assert_eq!(zero.settings, standard.settings, "{role}");
            assert_eq!(
                catalog.data_retention(&anthropic, &zero.model),
                Some(Duration::ZERO),
                "{role}: {}",
                zero.model
            );
            if role.as_str() == "main" {
                assert_eq!(zero.model.as_str(), "claude-opus-5-5");
            } else {
                assert_eq!(zero.model, standard.model, "{role}");
            }
        }
    }

    #[test]
    fn each_prioritized_provider_serves_every_role_directly() {
        let input = builtin_input();
        let role_ids: BTreeSet<&RoleId> = input.roles.keys().collect();
        let (global, _) = input.priority.for_role(&RoleId::from("main"));
        for provider in global {
            let prefs = input
                .providers
                .get(provider)
                .unwrap_or_else(|| panic!("{provider} is prioritized but has no preferences"));
            let served: BTreeSet<&RoleId> = prefs.roles.keys().collect();
            assert_eq!(served, role_ids, "{provider}");
        }
        // Every provider with preferences is in the priority order.
        for provider in input.providers.keys() {
            assert!(global.contains(provider), "{provider} is never tried");
        }
    }

    #[test]
    fn every_role_resolves_with_any_one_provider_available() {
        let catalog = catalog_table(&bundled_catalog());
        let input = builtin_input();
        for provider in &input.priority.global {
            let available = providers(&[provider.as_str()]);
            let resolver = Resolver::new(&input, &available, &catalog);
            for role in input.roles.keys() {
                let resolution = resolver
                    .resolve(role)
                    .unwrap_or_else(|err| panic!("{role} on {provider}: {err}"));
                assert_eq!(&resolution.provider, provider);
                assert_eq!(&resolution.served_by, role);
            }
        }
    }

    #[test]
    fn main_prefers_the_first_provider_and_utility_roles_use_smaller_models() {
        let bundled = bundled_catalog();
        let catalog = catalog_table(&bundled);
        let input = builtin_input();
        let available = providers(&["anthropic", "openai"]);
        let resolver = Resolver::new(&input, &available, &catalog);

        let main = resolver.resolve(&RoleId::from("main")).expect("main");
        assert_eq!(main.provider, ProviderId::from("anthropic"));

        let price = |provider: &ProviderId, model: &ModelId| {
            bundled
                .get(provider, model)
                .and_then(|m| m.pricing)
                .map(|p| p.output)
                .expect("priced")
        };
        for provider in &input.priority.global {
            let prefs = &input.providers[provider];
            let main_price = price(provider, &prefs.roles[&RoleId::from("main")].model);
            for role in ["utility", "summarizer", "title", "classifier"] {
                let model = &prefs.roles[&RoleId::from(role)].model;
                assert!(
                    price(provider, model) < main_price,
                    "{provider}: {role} uses {model}, no cheaper than main"
                );
            }
        }
    }

    #[test]
    fn falls_back_to_the_next_provider_without_credentials() {
        let catalog = catalog_table(&bundled_catalog());
        let input = builtin_input();
        let available = providers(&["openai"]);
        let resolution = Resolver::new(&input, &available, &catalog)
            .resolve(&RoleId::from("title"))
            .expect("title");
        assert_eq!(resolution.provider, ProviderId::from("openai"));
        assert_eq!(resolution.model, ModelId::from("gpt-6-luna"));
    }

    #[test]
    fn higher_layers_override_the_builtin_data() {
        let dir = tempfile::tempdir().expect("temp dir");
        let user = dir.path().join("config.toml");
        std::fs::write(
            &user,
            r#"
            [roles.title]
            description = "Writes a title."
            fallback = "main"

            [roles.reviewer]
            description = "Reviews a diff."
            fallback = "main"

            [providers.priority]
            global = ["openai", "anthropic"]

            [providers.anthropic.roles.title]
            model = "claude-sonnet-5-5"
            "#,
        )
        .expect("write user config");

        let input = load(
            &Loader::new()
                .defaults(builtin_table().expect("parses"))
                .user_file(&user),
        );
        dir.close().expect("clean up");

        let title = &input.roles[&RoleId::from("title")];
        assert_eq!(title.description, "Writes a title.");
        assert_eq!(title.fallback, Some(RoleId::from("main")));
        assert!(input.roles.contains_key(&RoleId::from("reviewer")));
        assert!(input.roles.contains_key(&RoleId::from("classifier")));
        assert_eq!(
            input.priority.global,
            [ProviderId::from("openai"), ProviderId::from("anthropic")]
        );
        let anthropic = &input.providers[&ProviderId::from("anthropic")];
        let title = &anthropic.roles[&RoleId::from("title")];
        assert_eq!(title.model, ModelId::from("claude-sonnet-5-5"));
        // Tables merge key by key, so the built-in effort is kept.
        assert_eq!(title.effort, Some(ReasoningEffort::Low));
        // Untouched preferences keep their built-in values.
        assert_eq!(
            anthropic.roles[&RoleId::from("main")].model,
            ModelId::from("claude-opus-5-6")
        );

        // A user role no provider lists is served through its fallback.
        let catalog = catalog_table(&bundled_catalog());
        let available = providers(&["anthropic", "openai"]);
        let reviewer = Resolver::new(&input, &available, &catalog)
            .resolve(&RoleId::from("reviewer"))
            .expect("reviewer");
        assert_eq!(reviewer.served_by, RoleId::from("main"));
        assert_eq!(reviewer.provider, ProviderId::from("openai"));
        assert_eq!(reviewer.model, ModelId::from("gpt-6.2-astra"));
    }
}
