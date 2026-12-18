//! Provider transports and host-only credential resolution for the CLI (#426).

pub(crate) mod chat;

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, anyhow};
use verona_catalog::model::Catalog;
use verona_config::load::Config;
use verona_core::roles::RoleProviders;
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_provider::adapter::ProviderAdapter;
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_compat::gemini::{self, GeminiClient};
use verona_provider_openai::client::OpenAiClient;
use verona_roles::{
    prefs::SessionOverride,
    resolve::{Availability, ModelCatalog, ProviderAvailability, Resolution, Resolver},
};
use verona_types::{ProviderId, RoleId};

/// A provider whose transport is built into this binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinProvider {
    Anthropic,
    OpenAi,
    Google,
}

/// One row of the built-in provider table.
struct Spec {
    /// The provider id, as the adapter crate names it.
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
                id: verona_provider_anthropic::lower::PROVIDER,
                base_url_var: "ANTHROPIC_BASE_URL",
                prompt_family: "claude",
            },
            Self::OpenAi => Spec {
                id: verona_provider_openai::lower::PROVIDER,
                base_url_var: "OPENAI_BASE_URL",
                prompt_family: "gpt",
            },
            Self::Google => Spec {
                id: gemini::PROVIDER,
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

    /// The API root from this provider's base-URL variable, if it is set.
    #[expect(
        clippy::disallowed_methods,
        reason = "#752 reads the base URLs from verona-config's environment snapshot"
    )]
    fn base_url(self) -> Result<Option<String>> {
        let var = self.base_url_var();
        std::env::var_os(var)
            .map(|base| {
                base.into_string()
                    .map_err(|_| anyhow!("{var} must be UTF-8"))
            })
            .transpose()
    }

    /// Build this provider's transport, honoring its base-URL variable.
    ///
    /// An adapter that checks model capabilities while lowering, such as
    /// Anthropic's image and document support and media count limits or
    /// OpenAI's reasoning support, reads them from `catalog`: the session's
    /// effective catalog, after `verona models refresh` or as a resumed
    /// session recorded it. `None` keeps the adapter's bundled snapshot,
    /// which only suits checking that the transport can be built.
    pub(crate) fn adapter(
        self,
        catalog: Option<&Arc<Catalog>>,
    ) -> Result<Arc<dyn ProviderAdapter>> {
        Ok(match self {
            Self::Anthropic => Arc::new(anthropic(catalog)?),
            Self::OpenAi => Arc::new(openai(catalog)?),
            Self::Google => {
                let mut client = GeminiClient::new()?;
                if let Some(base) = self.base_url()? {
                    client = client.with_base_url(&base)?;
                }
                Arc::new(client)
            }
        })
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

/// The headless transport for `provider`, lowering against `catalog` as
/// [`BuiltinProvider::adapter`] does.
pub(crate) fn adapter(
    provider: &str,
    catalog: Option<&Arc<Catalog>>,
) -> Result<Arc<dyn ProviderAdapter>> {
    BuiltinProvider::from_id(provider)
        .context("no headless transport registered for this provider")?
        .adapter(catalog)
}

/// The Anthropic client, honoring its base-URL variable and lowering
/// against `catalog` when one is given.
fn anthropic(catalog: Option<&Arc<Catalog>>) -> Result<AnthropicClient> {
    let mut client = AnthropicClient::new()?;
    if let Some(catalog) = catalog {
        client = client.with_catalog(Arc::clone(catalog));
    }
    if let Some(base) = BuiltinProvider::Anthropic.base_url()? {
        client = client.with_base_url(&base)?;
    }
    Ok(client)
}

/// The OpenAI client, honoring its base-URL variable and lowering against
/// `catalog` when one is given.
fn openai(catalog: Option<&Arc<Catalog>>) -> Result<OpenAiClient> {
    let mut client = OpenAiClient::new()?;
    if let Some(catalog) = catalog {
        client = client.with_catalog(Arc::clone(catalog));
    }
    if let Some(base) = BuiltinProvider::OpenAi.base_url()? {
        client = client.with_base_url(&base)?;
    }
    Ok(client)
}

/// Rebuilds a transport for another model catalog. See
/// [`RoleProviders::bind_catalog`].
type Rebuild = Box<dyn Fn(Arc<Catalog>) -> Arc<dyn ProviderAdapter> + Send + Sync>;

/// The headless transport for `provider` with `catalog`, and, when the
/// transport reads model capabilities from its catalog, how to rebuild it
/// for another one. Rebuilt clients share the original's connection pool.
fn cataloged(
    provider: &str,
    catalog: &Arc<Catalog>,
) -> Result<(Arc<dyn ProviderAdapter>, Option<Rebuild>)> {
    fn rebuildable<C: ProviderAdapter + Clone + 'static>(
        client: C,
        with_catalog: fn(C, Arc<Catalog>) -> C,
    ) -> (Arc<dyn ProviderAdapter>, Option<Rebuild>) {
        let template = client.clone();
        let rebuild: Rebuild =
            Box::new(move |catalog| Arc::new(with_catalog(template.clone(), catalog)));
        (Arc::new(client), Some(rebuild))
    }
    Ok(match provider {
        verona_provider_anthropic::lower::PROVIDER => {
            rebuildable(anthropic(Some(catalog))?, AnthropicClient::with_catalog)
        }
        verona_provider_openai::lower::PROVIDER => {
            rebuildable(openai(Some(catalog))?, OpenAiClient::with_catalog)
        }
        _ => (adapter(provider, Some(catalog))?, None),
    })
}

/// A single resolution snapshot. A credential helper is evaluated at most once per provider.
pub(crate) struct HeadlessProviders {
    pub(crate) registry: RoleProviders,
    pub(crate) secret_env: verona_credentials::environment::SecretEnvironment,
    unavailable: BTreeMap<ProviderId, String>,
}

impl HeadlessProviders {
    pub(crate) fn load(host: &Config, catalog: Catalog, chat: &chat::Clients) -> Result<Self> {
        let credentials = host
            .get_section::<CredentialsConfig>()
            .map_err(|_| anyhow!("invalid host credential configuration"))?
            .unwrap_or_default();
        let secret_env =
            verona_credentials::environment::SecretEnvironment::from_config(&credentials);
        let resolver = CredentialResolver::new(credentials);
        // Lowering and role resolution must agree on what each model supports.
        let shared = Arc::new(catalog.clone());
        let mut registry = RoleProviders::new(catalog);
        let mut unavailable = BTreeMap::new();
        let mut rebuilds = Vec::new();
        for provider in SUPPORTED.into_iter().chain(chat.names()) {
            let transport: Arc<dyn ProviderAdapter> = if let Some(client) = chat.client(provider) {
                client
            } else if let Ok((transport, rebuild)) = cataloged(provider, &shared) {
                rebuilds.extend(rebuild.map(|rebuild| (provider, rebuild)));
                transport
            } else {
                unavailable.insert(
                    provider.into(),
                    format!("invalid {provider} transport settings"),
                );
                continue;
            };
            if chat.anonymous(provider) {
                registry.register(
                    provider,
                    transport,
                    verona_provider::adapter::Credentials::None,
                );
                continue;
            }
            let key = match resolver.resolve(provider) {
                Ok(key) => key,
                Err(error) => {
                    unavailable.insert(provider.into(), error.to_string());
                    continue;
                }
            };
            registry.register_resolved(provider, transport, key);
        }
        // A server builds these transports once. A session it resumes swaps
        // in the catalog it recorded, and the Anthropic and OpenAI clients
        // follow.
        for (provider, rebuild) in rebuilds {
            registry.bind_catalog(provider, rebuild);
        }
        Ok(Self {
            registry,
            secret_env,
            unavailable,
        })
    }

    /// Select the startup transport against the same role and model the engine will pin.
    pub(crate) fn select(
        &self,
        config: &Config,
        role: &RoleId,
        model: Option<&str>,
    ) -> Result<Resolution> {
        let mut input = verona_roles::config::load_roles(config)?.input;
        let resolve = |input: &_| Resolver::new(input, self, &self.registry).resolve(role);
        let result = if let Some(model) = model {
            let model = model.into();
            let (order, _) = input.priority.for_role(role);
            // When an ID is cataloged, only its providers can serve it. A custom
            // deployment can still serve an uncataloged ID under normal role checks.
            let known = order
                .iter()
                .any(|p| self.registry.model_info(p, &model).is_some());
            let candidates: Vec<_> = order
                .iter()
                .filter(|p| !known || self.registry.model_info(p, &model).is_some())
                .cloned()
                .collect();
            let mut last_error = None;
            for provider in candidates {
                input
                    .overrides
                    .insert(role.clone(), SessionOverride::new(provider, model.clone()));
                match resolve(&input) {
                    Ok(choice) => return Ok(choice),
                    Err(err) => last_error = Some(err),
                }
            }
            Err(last_error
                .with_context(|| format!("no provider in priority order for role {role}"))?)
        } else {
            resolve(&input)
        };
        result.map_err(|err| {
            let reasons = self.unavailable_reasons();
            if reasons.is_empty() {
                anyhow!(err)
            } else {
                anyhow!("{err}: {reasons}")
            }
        })
    }

    pub(crate) fn unavailable_reasons(&self) -> String {
        self.unavailable
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join("; ")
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
                verona_provider_anthropic::lower::PROVIDER,
                verona_provider_openai::lower::PROVIDER,
                gemini::PROVIDER,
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
}
