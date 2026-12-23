//! Provider transports and host-only credential resolution for the CLI (#426).

pub(crate) mod chat;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::Result;
use verona_catalog::model::Catalog;
use verona_config::{
    env_snapshot::{BaseUrlError, EnvSnapshot},
    load::Config,
};
use verona_core::{
    controls::SessionSettings,
    roles::{RoleError, RoleProviders, resolver_input},
};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_provider::adapter::ProviderAdapter;
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_compat::gemini::GeminiClient;
use verona_provider_openai::client::OpenAiClient;
use verona_roles::{
    prefs::SessionOverride,
    resolve::{
        Availability, ProviderAvailability, Resolution, ResolveError, Resolver, ResolverInput,
        SkipReason, TraceStep,
    },
};
use verona_types::{
    ModelId, ProviderId, RoleId,
    endpoint::{ApiRoot, TlsOrLoopback},
    error::ErrorChain,
    escape::Escaped,
};

use super::catalog::refresh_advice;

/// A provider whose transport is built into this binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinProvider {
    Anthropic,
    OpenAi,
    Google,
}

/// One row of the built-in provider table.
struct Spec {
    /// Registration key in configuration, credentials and the catalog.
    id: &'static str,
    /// The environment variable that overrides the API root.
    base_url_var: &'static str,
    /// The system prompt family for this provider's models.
    prompt_family: &'static str,
}

impl BuiltinProvider {
    /// Every built-in provider, in the default provider order.
    pub(crate) const ALL: [Self; 3] = [Self::Anthropic, Self::OpenAi, Self::Google];

    // The one table of facts about each built-in provider.
    const fn spec(self) -> Spec {
        match self {
            Self::Anthropic => Spec {
                id: ProviderId::ANTHROPIC,
                base_url_var: "ANTHROPIC_BASE_URL",
                prompt_family: "claude",
            },
            Self::OpenAi => Spec {
                id: ProviderId::OPENAI,
                base_url_var: "OPENAI_BASE_URL",
                prompt_family: "gpt",
            },
            Self::Google => Spec {
                id: ProviderId::GOOGLE,
                base_url_var: "GEMINI_BASE_URL",
                prompt_family: "generic",
            },
        }
    }

    /// The provider id used in configuration, credentials and the catalog.
    pub(crate) const fn id(self) -> &'static str {
        self.spec().id
    }

    /// The environment variable that overrides this provider's API root.
    pub(crate) const fn base_url_var(self) -> &'static str {
        self.spec().base_url_var
    }

    /// The system prompt family for this provider's models.
    pub(crate) const fn prompt_family(self) -> &'static str {
        self.spec().prompt_family
    }

    /// The built-in provider with this id, if any.
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }

    /// Build this provider's transport, honoring its base-URL variable as
    /// the [environment snapshot](super::env_snapshot) holds it.
    ///
    /// Each adapter reads model capabilities from `catalog`, the session's
    /// effective catalog, after `verona models refresh` or as a resumed
    /// session recorded it. `None` keeps the adapter's bundled snapshot,
    /// which only suits checking that the transport can be built.
    pub(crate) fn adapter(
        self,
        catalog: Option<&Arc<Catalog>>,
    ) -> Result<Arc<dyn ProviderAdapter>> {
        self.adapter_in(super::env_snapshot(), catalog)
    }

    /// Build this provider's transport with the base URL from `env`, as
    /// [`adapter`](Self::adapter) does. An empty base-URL variable counts as
    /// unset.
    fn adapter_in(
        self,
        env: &EnvSnapshot,
        catalog: Option<&Arc<Catalog>>,
    ) -> Result<Arc<dyn ProviderAdapter>> {
        self.cataloged(env, catalog).map(|(client, _)| client)
    }

    /// Build the transport and the function that installs a resumed
    /// session's catalog, retaining its endpoint and HTTP connection pool.
    fn cataloged(
        self,
        env: &EnvSnapshot,
        catalog: Option<&Arc<Catalog>>,
    ) -> Result<(Arc<dyn ProviderAdapter>, Rebuild)> {
        fn rebuildable<C: ProviderAdapter + Clone + 'static>(
            client: C,
            catalog: Option<&Arc<Catalog>>,
            with_catalog: fn(C, Arc<Catalog>) -> C,
        ) -> (Arc<dyn ProviderAdapter>, Rebuild) {
            let client = match catalog {
                Some(catalog) => with_catalog(client, Arc::clone(catalog)),
                None => client,
            };
            let template = client.clone();
            let rebuild: Rebuild =
                Box::new(move |catalog| Arc::new(with_catalog(template.clone(), catalog)));
            (Arc::new(client), rebuild)
        }
        Ok(match self {
            Self::Anthropic => {
                let mut client = AnthropicClient::new()?;
                if let Some(base) = env.base_url::<ApiRoot>(self.base_url_var())? {
                    client = client.with_base_url(base)?;
                }
                rebuildable(client, catalog, AnthropicClient::with_catalog)
            }
            Self::OpenAi => {
                let mut client = OpenAiClient::new()?;
                if let Some(base) = env.base_url::<ApiRoot>(self.base_url_var())? {
                    client = client.with_base_url(base)?;
                }
                rebuildable(client, catalog, OpenAiClient::with_catalog)
            }
            Self::Google => {
                let mut client = GeminiClient::new()?;
                if let Some(base) = env.base_url::<TlsOrLoopback>(self.base_url_var())? {
                    client = client.with_base_url(base)?;
                }
                rebuildable(client, catalog, GeminiClient::with_catalog)
            }
        })
    }
}

/// Why [`BuiltinProvider::adapter`] could not build `provider`'s transport,
/// for a role-resolution trace or a report. Only the endpoint validator
/// guarantees that its whole chain is safe there, so any other cause stays
/// out.
pub(crate) fn transport_failure(provider: &ProviderId, error: anyhow::Error) -> String {
    let context = format!("invalid {provider} transport settings");
    if error.is::<BaseUrlError>() {
        format!("{:#}", error.context(context))
    } else {
        context
    }
}

/// The ids of the built-in providers, in the default provider order.
pub(crate) const SUPPORTED: [&str; BuiltinProvider::ALL.len()] = {
    let mut ids = [""; BuiltinProvider::ALL.len()];
    let mut i = 0;
    while i < ids.len() {
        ids[i] = BuiltinProvider::ALL[i].id();
        i += 1;
    }
    ids
};

/// Rebuilds a transport for another model catalog. See
/// [`RoleProviders::bind_catalog`].
type Rebuild = Box<dyn Fn(Arc<Catalog>) -> Arc<dyn ProviderAdapter> + Send + Sync>;

/// Why no provider can serve a role, with the model that `--model` names
/// (#1208) or with the models that the configuration names (#1218).
#[derive(Debug, thiserror::Error)]
pub(crate) enum SelectModelError {
    /// The role's priority order is empty.
    #[error("no provider in priority order for role {}", Escaped::line(role))]
    NoPriority { role: RoleId },
    /// `--model` holds a provider and the id of one of its models, the form
    /// that `verona models list` prints.
    #[error("`--model` takes the id alone: pass `{id}` instead of `{model}`")]
    WithProvider { id: ModelId, model: ModelId },
    /// The catalog does not have the model under any provider.
    #[error("the model catalog does not know `{model}`; `verona models refresh` may add it")]
    UnknownModel {
        model: ModelId,
        /// Set when every provider is unavailable, whatever the model.
        #[source]
        unavailable: Option<Box<Refused>>,
    },
    /// The catalog has the model, but this build and its host settings have
    /// no transport for any provider that offers it. A refreshed catalog
    /// lists many such providers.
    #[error(
        "the model catalog lists `{model}` only under providers that Verona has no transport for; \
         `verona models refresh` may add it under another"
    )]
    NoTransport {
        model: ModelId,
        /// Set when every provider in the role's order is unavailable,
        /// whatever the model.
        #[source]
        unavailable: Option<Box<Refused>>,
    },
    /// The catalog has the model under providers with a transport, but the
    /// role's priority order leaves all of them out.
    #[error(
        "no provider in the priority order of role `{role}` offers `{model}`; \
         the model catalog lists it under {}",
        .providers.iter().map(ProviderId::as_str).collect::<Vec<_>>().join(", ")
    )]
    OutsidePriority {
        role: RoleId,
        model: ModelId,
        /// The providers with a transport that have the model.
        providers: Vec<ProviderId>,
        /// Set when every provider in the order is unavailable, whatever the
        /// model.
        #[source]
        unavailable: Option<Box<Refused>>,
    },
    /// Every provider in the order that has the model was refused.
    #[error(transparent)]
    Refused(#[from] Refused),
    /// Without `--model`, every provider tried for the role or for a role it
    /// falls back to was skipped.
    #[error(
        "no provider can serve role `{}` or its fallbacks: {}{}",
        Escaped::line(role),
        Escaped::line(skips(role, skipped)),
        .advice.map_or_default(|advice| format!("; {advice}"))
    )]
    Unserved {
        role: RoleId,
        /// Each provider with the role it was tried for, in the order tried.
        skipped: Vec<(RoleId, ProviderId, SkipReason)>,
        /// From [`refresh_advice`].
        advice: Option<&'static str>,
    },
    /// The role definitions cannot be resolved for any provider, or a
    /// resumed session pins the role to a provider that cannot serve it.
    #[error(transparent)]
    Resolve(#[from] ResolveError),
}

/// Lists why providers were skipped for `requested`, and names the role when
/// it is a fallback.
fn skips(requested: &RoleId, skipped: &[(RoleId, ProviderId, SkipReason)]) -> String {
    skipped
        .iter()
        .map(|(role, provider, reason)| {
            if role == requested {
                format!("{provider}: {reason}")
            } else {
                format!("{provider} for role `{role}`: {reason}")
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The providers refused for a role and model, in priority order.
#[derive(Debug, thiserror::Error)]
#[error(
    "no provider can serve `{model}` for role `{role}`: {}",
    Escaped::line(.reasons.iter().map(|(provider, reason)| format!("{provider}: {reason}")).collect::<Vec<_>>().join("; "))
)]
pub(crate) struct Refused {
    role: RoleId,
    model: ModelId,
    reasons: Vec<(ProviderId, SkipReason)>,
}

/// A single resolution snapshot. A credential helper is evaluated at most once per provider.
#[derive(Clone)]
pub(crate) struct HeadlessProviders {
    pub(crate) registry: RoleProviders,
    pub(crate) secret_env: verona_credentials::environment::SecretEnvironment,
    catalog: Arc<Catalog>,
    /// Whether a refresh may add a model to `catalog`, for [`refresh_advice`].
    pub(crate) refreshable: bool,
    unavailable: BTreeMap<ProviderId, String>,
}

impl HeadlessProviders {
    /// `catalog` is the one that new sessions use, and `refreshable` is its
    /// [`Loaded::has_saved`].
    ///
    /// [`Loaded::has_saved`]: verona_catalog::refresh::Loaded::has_saved
    pub(crate) fn load(
        host: &Config,
        catalog: Catalog,
        refreshable: bool,
        chat: &chat::Clients,
    ) -> Result<Self> {
        let credentials = host.get_section::<CredentialsConfig>()?.unwrap_or_default();
        let secret_env =
            verona_credentials::environment::SecretEnvironment::from_config(&credentials);
        let resolver = CredentialResolver::new(credentials);
        // Lowering and role resolution must agree on what each model supports.
        let shared = Arc::new(catalog.clone());
        let mut registry = RoleProviders::new(catalog);
        let mut unavailable = BTreeMap::new();
        let mut rebuilds = Vec::new();
        for provider in SUPPORTED.into_iter().chain(chat.names()) {
            let id = ProviderId::new(provider);
            let transport: Arc<dyn ProviderAdapter> = if let Some(client) = chat.client(provider) {
                client
            } else if let Some(builtin) = BuiltinProvider::from_id(provider) {
                let (transport, rebuild) =
                    match builtin.cataloged(super::env_snapshot(), Some(&shared)) {
                        Ok(pair) => pair,
                        Err(error) => {
                            let reason = transport_failure(&id, error);
                            unavailable.insert(id, reason);
                            continue;
                        }
                    };
                rebuilds.push((provider, rebuild));
                transport
            } else {
                unavailable.insert(id, format!("invalid {provider} transport settings"));
                continue;
            };
            if chat.anonymous(provider) {
                registry.register(id, transport, verona_provider::adapter::Credentials::None);
                continue;
            }
            let key = match resolver.resolve(&id) {
                Ok(key) => key,
                Err(error) => {
                    unavailable.insert(id, ErrorChain::new(&error).to_string());
                    continue;
                }
            };
            registry.register_resolved(id, transport, key);
        }
        // All the sessions of an engine share these transports. A session it
        // resumes swaps in the catalog it recorded, and the built-in clients
        // follow.
        for (provider, rebuild) in rebuilds {
            registry.bind_catalog(provider, rebuild);
        }
        Ok(Self {
            registry,
            secret_env,
            catalog: shared,
            refreshable,
            unavailable,
        })
    }

    /// The same providers with the catalog that a resumed session recorded,
    /// which a refresh never changes.
    pub(crate) fn with_recorded(&self, catalog: Arc<Catalog>) -> Self {
        let mut providers = self.clone();
        providers.registry.set_catalog(Arc::clone(&catalog));
        providers.catalog = catalog;
        providers.refreshable = false;
        providers
    }

    /// Select the startup transport against the same role and model the engine will pin.
    pub(crate) fn select(
        &self,
        config: &Config,
        role: &RoleId,
        model: Option<&ModelId>,
    ) -> Result<Resolution> {
        let input = verona_roles::config::load_roles(config)?.input;
        Ok(match model {
            Some(model) => self.select_model(input, role, model)?,
            None => self.resolve(&input, role)?,
        })
    }

    /// Select the transport of a resumed session from the settings and pins
    /// that it recorded. Call it on [`with_recorded`](Self::with_recorded) for
    /// a session that recorded a catalog.
    pub(crate) fn resume(&self, settings: &SessionSettings) -> Result<Resolution> {
        let role = settings.role();
        match self.registry.candidates(settings, role) {
            Ok(candidates) => Ok(candidates.primary),
            // The registry cannot say why a provider is not registered, so
            // resolve again with the reasons that `load` kept.
            Err(RoleError::Resolve(_)) => Ok(self.resolve(&resolver_input(settings)?, role)?),
            Err(error) => Err(error.into()),
        }
    }

    /// Resolve `role`, or say why each provider that was tried was skipped.
    fn resolve(
        &self,
        input: &ResolverInput,
        role: &RoleId,
    ) -> Result<Resolution, SelectModelError> {
        let trace = match Resolver::new(input, self, &self.registry).resolve(role) {
            Ok(choice) => return Ok(choice),
            Err(ResolveError::Unresolved { trace, .. }) => trace,
            Err(
                error @ (ResolveError::UnknownRole { .. }
                | ResolveError::FallbackCycle { .. }
                | ResolveError::OverrideRejected { .. }),
            ) => return Err(error.into()),
        };
        let role = role.clone();
        let mut skipped: Vec<(RoleId, ProviderId, SkipReason)> = Vec::new();
        for step in trace.steps() {
            // A policy that ruled out the preferred model is why its
            // substitute was tried, so its reason comes first.
            let (TraceStep::Skip {
                role: tried,
                provider,
                reason,
            }
            | TraceStep::Substitute {
                role: tried,
                provider,
                reason,
                ..
            }) = step
            else {
                continue;
            };
            let reason = self
                .skip_with_credentials(input, &role, tried, provider)
                .unwrap_or_else(|| reason.clone());
            // A role and its fallback often share a reason, such as a missing
            // key, so give it once.
            if !skipped
                .iter()
                .any(|(_, p, seen)| p == provider && *seen == reason)
            {
                skipped.push((tried.clone(), provider.clone(), reason));
            }
        }
        Err(if skipped.is_empty() {
            SelectModelError::NoPriority { role }
        } else {
            let reasons = skipped.iter().map(|(_, _, reason)| reason);
            SelectModelError::Unserved {
                advice: refresh_advice(self.refreshable, reasons),
                role,
                skipped,
            }
        })
    }

    /// Why an unavailable `provider` would be skipped for `tried`, which is
    /// `requested` or one of its fallbacks, even if it were available.
    ///
    /// The resolver checks availability first, so a missing key hides a
    /// missing preference or an unsuitable model, which a key would not fix.
    fn skip_with_credentials(
        &self,
        input: &ResolverInput,
        requested: &RoleId,
        tried: &RoleId,
        provider: &ProviderId,
    ) -> Option<SkipReason> {
        if !self.unavailable.contains_key(provider) {
            return None;
        }
        let only = BTreeSet::from([provider.clone()]);
        let outcome = Resolver::new(input, &only, &self.registry).resolve(requested);
        let trace = match &outcome {
            Ok(choice) => &choice.trace,
            Err(error) => error.trace(),
        };
        trace
            .skipped()
            .find(|&(role, skipped, _)| role == tried && skipped == provider)
            .map(|(_, _, reason)| reason.clone())
    }

    /// Pin `role` to the first provider in its priority order that can serve
    /// `model`.
    fn select_model(
        &self,
        mut input: ResolverInput,
        role: &RoleId,
        model: &ModelId,
    ) -> Result<Resolution, SelectModelError> {
        let holders: BTreeSet<_> = self
            .catalog
            .providers()
            .filter(|&provider| self.catalog.get(provider, model).is_some())
            .collect();
        let (order, _) = input.priority.for_role(role);
        // When an ID is cataloged, only its providers can serve it. A custom
        // deployment can still serve an uncataloged ID under normal role checks.
        let known = order.iter().any(|provider| holders.contains(provider));
        let mut tried = BTreeSet::new();
        let mut reasons = Vec::new();
        for provider in order
            .iter()
            .filter(|&p| (!known || holders.contains(p)) && tried.insert(p))
        {
            input.overrides.insert(
                role.clone(),
                SessionOverride::new(provider.clone(), model.clone()),
            );
            match Resolver::new(&input, self, &self.registry).resolve(role) {
                Ok(choice) => return Ok(choice),
                Err(ResolveError::OverrideRejected {
                    provider, reason, ..
                }) => {
                    // Without the policy this provider would get an
                    // uncataloged model, so no other one gets it instead.
                    let settled = !known && reason.is_data_policy();
                    reasons.push((provider, reason));
                    if settled {
                        break;
                    }
                }
                // The role itself is at fault, so no other provider would help.
                Err(
                    error @ (ResolveError::UnknownRole { .. }
                    | ResolveError::FallbackCycle { .. }
                    | ResolveError::Unresolved { .. }),
                ) => return Err(error.into()),
            }
        }
        if reasons.is_empty() {
            return Err(SelectModelError::NoPriority { role: role.clone() });
        }
        let none_available = reasons
            .iter()
            .all(|(_, reason)| matches!(reason, SkipReason::Unavailable { .. }));
        let refused = Refused {
            role: role.clone(),
            model: model.clone(),
            reasons,
        };
        // A policy refuses an uncataloged model that the role itself would take.
        if known || refused.reasons.iter().any(|(_, r)| r.is_data_policy()) {
            return Err(refused.into());
        }
        // An available provider refuses an uncataloged model only because the
        // role has requirements. The others would then refuse it with a key
        // too, so why they are unavailable helps only when all of them are.
        let unavailable = none_available.then(|| Box::new(refused));
        let model = model.clone();
        // Adding a provider without a transport to the order would not help.
        let providers: Vec<_> = holders
            .iter()
            .copied()
            .filter(|&provider| self.has_transport(provider))
            .cloned()
            .collect();
        Err(if !providers.is_empty() {
            SelectModelError::OutsidePriority {
                role: role.clone(),
                model,
                providers,
                unavailable,
            }
        } else if let Some(id) = self.without_provider(&model) {
            // Checked before `NoTransport`: a refreshed catalog also lists
            // gateways whose own model ids have this form.
            SelectModelError::WithProvider { id, model }
        } else if holders.is_empty() {
            SelectModelError::UnknownModel { model, unavailable }
        } else {
            SelectModelError::NoTransport { model, unavailable }
        })
    }

    /// The model's id alone, if `model` is `provider/id` and the catalog has
    /// that id under that provider.
    fn without_provider(&self, model: &ModelId) -> Option<ModelId> {
        self.catalog.providers().find_map(|provider| {
            let id = model
                .as_str()
                .strip_prefix(provider.as_str())?
                .strip_prefix('/')?;
            self.catalog.get(provider, id).map(|_| ModelId::new(id))
        })
    }

    /// Whether [`load`](Self::load) considered `provider`, even if its
    /// credentials or settings then made it unavailable.
    fn has_transport(&self, provider: &ProviderId) -> bool {
        self.registry.get(provider).is_some() || self.unavailable.contains_key(provider)
    }
}

impl ProviderAvailability for HeadlessProviders {
    fn availability(&self, provider: &ProviderId) -> Availability {
        if self.registry.get(provider).is_some() {
            Availability::Available
        } else {
            Availability::Unavailable {
                reason: self
                    .unavailable
                    .get(provider)
                    .cloned()
                    .unwrap_or_else(|| "no headless transport registered for this provider".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_each_provider_by_its_adapter_id_and_base_url_variable() {
        assert_eq!(
            SUPPORTED,
            [
                verona_types::ANTHROPIC_ADAPTER.as_str(),
                verona_types::OPENAI_ADAPTER.as_str(),
                verona_types::GOOGLE_ADAPTER.as_str(),
            ]
        );
        let rows: Vec<_> = BuiltinProvider::ALL
            .into_iter()
            .map(|p| (p.id(), p.base_url_var(), p.prompt_family()))
            .collect();
        assert_eq!(
            rows,
            [
                ("anthropic", "ANTHROPIC_BASE_URL", "claude"),
                ("openai", "OPENAI_BASE_URL", "gpt"),
                ("google", "GEMINI_BASE_URL", "generic"),
            ]
        );
        for provider in BuiltinProvider::ALL {
            assert_eq!(BuiltinProvider::from_id(provider.id()), Some(provider));
        }
        assert_eq!(BuiltinProvider::from_id("chat"), None);
    }

    #[test]
    fn only_gemini_requires_https_for_a_remote_provider_root() {
        let vars = BuiltinProvider::ALL.map(BuiltinProvider::base_url_var);
        let env =
            EnvSnapshot::from_pairs(vars.map(|var| (var, "http://gateway.example/v1")), &vars);
        for provider in [BuiltinProvider::Anthropic, BuiltinProvider::OpenAi] {
            assert!(provider.adapter_in(&env, None).is_ok());
        }
        let Err(error) = BuiltinProvider::Google.adapter_in(&env, None) else {
            panic!("Google accepted remote HTTP");
        };
        assert!(format!("{error:#}").contains("GEMINI_BASE_URL"));
        assert!(matches!(
            error.downcast_ref::<BaseUrlError>(),
            Some(BaseUrlError::Invalid {
                source: verona_types::InvalidEndpoint::HttpsRequiredOffLoopback,
                ..
            })
        ));
    }

    #[test]
    fn google_uses_a_supplied_catalog_instead_of_the_bundled_snapshot() {
        let provider = BuiltinProvider::Google;
        let var = provider.base_url_var();
        let env = EnvSnapshot::from_pairs([(var, "")], &[var]);
        let gemma = ModelId::from("gemma-4-31b-it");
        let bundled = provider.adapter_in(&env, None).unwrap();
        assert!(!bundled.capabilities(&gemma).documents);
        // The model is absent from this snapshot, so the unknown-model
        // fallback permits inline documents.
        let supplied = provider.adapter_in(&env, Some(&Arc::default())).unwrap();
        assert!(supplied.capabilities(&gemma).documents);
    }

    #[test]
    fn each_transport_reads_its_base_url_from_the_snapshot_and_an_empty_one_counts_as_unset() {
        let vars = BuiltinProvider::ALL.map(BuiltinProvider::base_url_var);
        let empty = EnvSnapshot::from_pairs(vars.map(|var| (var, "")), &vars);
        let invalid = EnvSnapshot::from_pairs(vars.map(|var| (var, "file:///fixture")), &vars);
        for provider in BuiltinProvider::ALL {
            assert!(provider.adapter_in(&empty, None).is_ok(), "{provider:?}");
            assert!(provider.adapter_in(&invalid, None).is_err(), "{provider:?}");
            // Only the provider's own variable applies to it.
            let others = EnvSnapshot::from_pairs(
                vars.into_iter()
                    .filter(|&var| var != provider.base_url_var())
                    .map(|var| (var, "file:///fixture")),
                &vars,
            );
            assert!(provider.adapter_in(&others, None).is_ok(), "{provider:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_base_url_that_is_not_unicode_names_its_variable() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let var = BuiltinProvider::OpenAi.base_url_var();
        let env = EnvSnapshot::from_pairs([(OsStr::new(var), OsStr::from_bytes(b"\xff"))], &[var]);
        let Err(err) = BuiltinProvider::OpenAi.adapter_in(&env, None) else {
            panic!("a base URL that is not Unicode was accepted");
        };
        assert_eq!(err.to_string(), "OPENAI_BASE_URL must be UTF-8");
    }
}
