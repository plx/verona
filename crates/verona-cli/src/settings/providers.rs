//! Provider transports and host-only credential resolution for the CLI (#426).

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, bail};
use verona_catalog::model::Catalog;
use verona_config::load::Config;
use verona_core::roles::RoleProviders;
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_credentials::secret::ExposeSecret;
use verona_provider::adapter::{Credentials, ProviderAdapter, Secret};
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_openai::client::OpenAiClient;
use verona_roles::{
    prefs::ProviderId,
    resolve::{Availability, ProviderAvailability},
};

pub(crate) const SUPPORTED: [&str; 2] = [
    verona_provider_anthropic::lower::PROVIDER,
    verona_provider_openai::lower::PROVIDER,
];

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
        _ => bail!("no headless transport registered for this provider"),
    }
}

/// A single resolution snapshot. A credential helper is evaluated at most once per provider.
pub(crate) struct HeadlessProviders {
    pub(crate) registry: RoleProviders,
    unavailable: BTreeMap<ProviderId, String>,
}

impl HeadlessProviders {
    pub(crate) fn load(host: &Config, catalog: Catalog) -> Result<Self> {
        let resolver = CredentialResolver::new(
            host.section::<CredentialsConfig>("credentials")?
                .unwrap_or_default(),
        );
        let mut registry = RoleProviders::new(catalog);
        let mut unavailable = BTreeMap::new();
        for provider in SUPPORTED {
            let Ok(transport) = adapter(provider) else {
                unavailable.insert(
                    provider.into(),
                    format!("invalid {provider} transport settings"),
                );
                continue;
            };
            let key = match resolver.resolve(provider) {
                Ok(key) => key,
                Err(error) => {
                    unavailable.insert(provider.into(), error.to_string());
                    continue;
                }
            };
            let credentials = Credentials::ApiKey(Secret::new(key.key.expose_secret()));
            registry.register(provider, transport, credentials);
        }
        Ok(Self {
            registry,
            unavailable,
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
