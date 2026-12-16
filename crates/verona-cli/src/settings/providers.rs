//! Provider transports and host-only credential resolution for the CLI (#426).

pub(crate) mod chat;

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, anyhow, bail};
use verona_catalog::model::Catalog;
use verona_config::load::Config;
use verona_core::roles::RoleProviders;
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_provider::adapter::ProviderAdapter;
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_compat::gemini::{self, GeminiClient};
use verona_provider_openai::client::OpenAiClient;
use verona_roles::{
    prefs::{ProviderId, SessionOverride},
    resolve::{Availability, ModelCatalog, ProviderAvailability, Resolution, Resolver},
    role::RoleId,
};

pub(crate) const SUPPORTED: [&str; 3] = [
    verona_provider_anthropic::lower::PROVIDER,
    verona_provider_openai::lower::PROVIDER,
    gemini::PROVIDER,
];

/// The headless transport for `provider`.
///
/// An adapter that checks model capabilities while lowering, such as
/// Anthropic's image and document support and media count limits or OpenAI's
/// reasoning support, reads them from `catalog`: the session's effective
/// catalog, after `verona models refresh` or as a resumed session recorded
/// it. `None` keeps the adapter's bundled snapshot, which only suits checking
/// that the transport can be built.
pub(crate) fn adapter(
    provider: &str,
    catalog: Option<&Arc<Catalog>>,
) -> Result<Arc<dyn ProviderAdapter>> {
    match provider {
        "anthropic" => Ok(Arc::new(anthropic(catalog)?)),
        "openai" => Ok(Arc::new(openai(catalog)?)),
        gemini::PROVIDER => {
            let mut client = GeminiClient::new()?;
            if let Some(base) = std::env::var_os("GEMINI_BASE_URL") {
                client = client
                    .with_base_url(base.to_str().context("GEMINI_BASE_URL must be UTF-8")?)?;
            }
            Ok(Arc::new(client))
        }
        _ => bail!("no headless transport registered for this provider"),
    }
}

fn anthropic(catalog: Option<&Arc<Catalog>>) -> Result<AnthropicClient> {
    let mut client = AnthropicClient::new()?;
    if let Some(catalog) = catalog {
        client = client.with_catalog(Arc::clone(catalog));
    }
    if let Some(base) = std::env::var_os("ANTHROPIC_BASE_URL") {
        client =
            client.with_base_url(base.to_str().context("ANTHROPIC_BASE_URL must be UTF-8")?)?;
    }
    Ok(client)
}

fn openai(catalog: Option<&Arc<Catalog>>) -> Result<OpenAiClient> {
    let mut client = OpenAiClient::new()?;
    if let Some(catalog) = catalog {
        client = client.with_catalog(Arc::clone(catalog));
    }
    if let Some(base) = std::env::var_os("OPENAI_BASE_URL") {
        client = client.with_base_url(base.to_str().context("OPENAI_BASE_URL must be UTF-8")?)?;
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
            .section::<CredentialsConfig>("credentials")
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
