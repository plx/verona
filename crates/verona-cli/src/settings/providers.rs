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

#[expect(
    clippy::disallowed_methods,
    reason = "#752 reads the base URLs from verona-config's environment snapshot"
)]
pub(crate) fn adapter(provider: &str) -> Result<Arc<dyn ProviderAdapter>> {
    match provider {
        "anthropic" => {
            let mut client = AnthropicClient::new()?;
            if let Some(base) = std::env::var_os("ANTHROPIC_BASE_URL") {
                client = client
                    .with_base_url(base.to_str().context("ANTHROPIC_BASE_URL must be UTF-8")?)?;
            }
            Ok(Arc::new(client))
        }
        "openai" => {
            let mut client = OpenAiClient::new()?;
            if let Some(base) = std::env::var_os("OPENAI_BASE_URL") {
                client = client
                    .with_base_url(base.to_str().context("OPENAI_BASE_URL must be UTF-8")?)?;
            }
            Ok(Arc::new(client))
        }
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
        let mut registry = RoleProviders::new(catalog);
        let mut unavailable = BTreeMap::new();
        for provider in SUPPORTED.into_iter().chain(chat.names()) {
            let transport: Arc<dyn ProviderAdapter> = if let Some(client) = chat.client(provider) {
                client
            } else if let Ok(adapter) = adapter(provider) {
                adapter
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
