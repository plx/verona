//! Host-only Chat Completions registrations and explicit model limits (#157).

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use verona_catalog::model::{Catalog, Features, Modalities, Model, ModelKind, ModelStatus};
use verona_config::{
    layer::Origin,
    load::{Config, ConfigError},
    schema::CHAT_COMPLETIONS,
};
use verona_provider_compat::chat::{
    ChatClient,
    local::{LocalServer, suggested_output_limit},
};
use verona_types::{
    BilledTokens, HttpEndpoint, ModelId, ProviderId,
    endpoint::{ApiRoot, LocalApiRoot},
};

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Auth {
    #[default]
    Bearer,
    None,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deployment {
    base_url: HttpEndpoint<ApiRoot>,
    profile: Option<LocalServer>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    auth: Auth,
    #[serde(default)]
    models: BTreeMap<String, Limits>,
}

/// A model's limits as the host settings give them, in the provider's billed
/// tokens. [`Clients::load`] checks them and converts each once.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    context_window: u64,
    output_limit: Option<u64>,
    #[serde(default)]
    tools: bool,
}

pub(crate) struct Clients {
    entries: BTreeMap<String, (Arc<ChatClient>, Auth)>,
    models: Vec<Model>,
    small_windows: BTreeMap<ProviderId, BTreeSet<ModelId>>,
}

impl Clients {
    pub(crate) fn load(host: &Config) -> Result<Self> {
        let entries = host
            .section::<BTreeMap<String, Deployment>>(&CHAT_COMPLETIONS)
            .map_err(|mut error| {
                // A serde message and the recorded -c argument can contain
                // a URL or a header. Keep only the key and its location.
                if let ConfigError::Invalid { message, at, .. } = &mut error {
                    *message = "invalid chat_completions host settings".into();
                    if let Some(source) = at
                        && let Origin::Flag { text } = &mut source.origin
                    {
                        text.clear();
                    }
                }
                error
            })?
            .unwrap_or_default();
        let mut clients = Self {
            entries: BTreeMap::new(),
            models: vec![],
            small_windows: BTreeMap::new(),
        };
        for (name, d) in entries {
            ensure!(
                !super::SUPPORTED.contains(&name.as_str()) && name != "priority",
                "reserved provider name in chat_completions"
            );
            let client = match d.profile {
                Some(server) => {
                    let root = d.base_url.for_policy::<LocalApiRoot>().with_context(|| {
                        format!(
                            "invalid {}",
                            CHAT_COMPLETIONS.key([name.as_str(), "base_url"])
                        )
                    })?;
                    server.client(name.as_str(), root)?
                }
                None => ChatClient::new(name.as_str(), d.base_url)?,
            }
            .with_headers(&d.headers)?;
            for (id, limits) in d.models {
                let output_limit = limits
                    .output_limit
                    .or_else(|| {
                        d.profile
                            .and_then(|_| suggested_output_limit(limits.context_window))
                    })
                    .ok_or_else(|| anyhow!("missing output_limit for {name}"))?;
                ensure!(
                    !id.is_empty()
                        && id == id.trim()
                        && output_limit > 0
                        && output_limit <= limits.context_window
                        && (d.profile.is_none() || output_limit < limits.context_window),
                    "invalid Chat Completions model or token limits for {name}"
                );
                let provider = ProviderId::new(name.as_str());
                let model = ModelId::new(id.as_str());
                if d.profile.is_some() && limits.context_window <= 16_384 {
                    clients
                        .small_windows
                        .entry(provider.clone())
                        .or_default()
                        .insert(model.clone());
                }
                clients.models.push(Model {
                    provider,
                    id: model,
                    aliases: vec![],
                    name: id,
                    kind: ModelKind::Llm,
                    context_window: BilledTokens::new(limits.context_window),
                    input_limit: None,
                    output_limit: BilledTokens::new(output_limit),
                    pricing: None,
                    modalities: Modalities::text(),
                    features: Features {
                        tools: limits.tools,
                        ..Features::default()
                    },
                    knowledge_cutoff: None,
                    release_date: None,
                    deprecation_date: None,
                    status: ModelStatus::default(),
                });
            }
            clients.entries.insert(name, (Arc::new(client), d.auth));
        }
        Ok(clients)
    }

    pub(crate) fn small_window(&self, selection: &verona_roles::resolve::Resolution) -> bool {
        self.small_windows
            .get(&selection.provider)
            .is_some_and(|models| models.contains(&selection.model))
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub(super) fn client(&self, name: &str) -> Option<Arc<ChatClient>> {
        self.entries.get(name).map(|(client, _)| Arc::clone(client))
    }

    pub(crate) fn anonymous(&self, name: &str) -> bool {
        matches!(self.entries.get(name), Some((_, Auth::None)))
    }

    // A host declaration wins for that provider and model only. This runs
    // before a new session freezes its catalog, never on a saved snapshot.
    pub(crate) fn catalog(&self, catalog: Catalog) -> Result<Catalog> {
        if self.models.is_empty() {
            return Ok(catalog);
        }
        let keep = catalog.models().filter(|m| {
            !self
                .models
                .iter()
                .any(|over| over.provider == m.provider && over.id == m.id)
        });
        Ok(Catalog::new(
            catalog.snapshot_date().map(str::to_owned),
            keep.chain(self.models.iter()).cloned(),
        )?)
    }
}
