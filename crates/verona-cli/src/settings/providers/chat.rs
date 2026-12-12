//! Host-only Chat Completions registrations and explicit model limits (#157).

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};
use verona_catalog::model::{Catalog, Features, Modalities, Model, ModelKind, ModelStatus};
use verona_config::load::Config;
use verona_provider_compat::chat::ChatClient;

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
    base_url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    auth: Auth,
    #[serde(default)]
    models: BTreeMap<String, Limits>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    context_window: u64,
    output_limit: u64,
    #[serde(default)]
    tools: bool,
}

pub(crate) struct Clients {
    entries: BTreeMap<String, (Arc<ChatClient>, Auth)>,
    models: Vec<Model>,
}

impl Clients {
    pub(crate) fn load(host: &Config) -> Result<Self> {
        let entries = host
            .section::<BTreeMap<String, Deployment>>("chat_completions")
            .map_err(|_| anyhow!("invalid chat_completions host settings"))?
            .unwrap_or_default();
        let mut clients = Self {
            entries: BTreeMap::new(),
            models: vec![],
        };
        for (name, d) in entries {
            ensure!(
                !super::SUPPORTED.contains(&name.as_str()) && name != "priority",
                "reserved provider name in chat_completions"
            );
            let client = ChatClient::new(&name, &d.base_url)?.with_headers(&d.headers)?;
            for (id, limits) in d.models {
                ensure!(
                    !id.is_empty()
                        && id == id.trim()
                        && limits.output_limit > 0
                        && limits.output_limit <= limits.context_window,
                    "invalid Chat Completions model or token limits for {name}"
                );
                clients.models.push(Model {
                    provider: name.as_str().into(),
                    id: id.as_str().into(),
                    aliases: vec![],
                    name: id,
                    kind: ModelKind::Llm,
                    context_window: limits.context_window,
                    input_limit: None,
                    output_limit: limits.output_limit,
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
