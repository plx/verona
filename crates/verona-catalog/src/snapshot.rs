//! The models.dev loader and the bundled catalog snapshot.
//!
//! [`from_models_dev_str`] reads the JSON that `https://models.dev/api.json`
//! serves: an object of providers, each with a `models` object keyed by model
//! id. Fields the loader does not use are ignored, so new models.dev fields
//! do not break loading.
//!
//! The loader also reads four Verona fields that models.dev does not have, so
//! that an override file in the same shape can set them: `aliases` (a list of
//! names), `kind` (`"llm"` or `"decision"`), `caching` (a bool), and
//! `deprecation_date`.
//!
//! [`bundled`] loads a trimmed copy of models.dev that is compiled into the
//! crate. It holds selected Anthropic, Google and OpenAI language models,
//! as fetched on [`SNAPSHOT_DATE`].
//!
//! Owned by #55: Model catalog types and bundled snapshot.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_types::{BilledTokens, ModelId, ProviderId, escape::Escaped, time::Timestamp};

use crate::model::{
    Catalog, CatalogError, Features, Modalities, Modality, Model, ModelKind, ModelStatus, Pricing,
};

/// The day the bundled snapshot was fetched, as `YYYY-MM-DD`.
///
/// Eleven entries differ from that fetch on purpose (#1189):
///
/// - `gemini-2.5-pro`, `gemini-3.6-flash`, `gemini-3.7-flash`,
///   `gemini-3.8-flash` and `gemini-flash-latest` keep the prices Google
///   charges through 31 December 2026. models.dev already lists the doubled
///   prices that start on 1 January 2027.
/// - `gpt-5`, `gpt-5-mini`, `gpt-5-nano`, `gpt-5-pro`, `o3` and `o3-pro` stay
///   as they were, although models.dev no longer lists them.
pub const SNAPSHOT_DATE: &str = "2026-12-22";

/// When the bundled snapshot last changed, whether by a fetch or by hand:
/// 2026-12-22T16:46:00Z.
///
/// A catalog that was saved earlier is older than this snapshot, so
/// [`CatalogCache::load`](crate::refresh::CatalogCache::load) passes it over.
/// `date -u +%s` prints the value for a change made now.
pub const SNAPSHOT_CHANGED: Timestamp = Timestamp::from_unix_secs(1_797_957_960);

/// Where the bundled snapshot was fetched from.
pub const SNAPSHOT_SOURCE: &str = "https://models.dev/api.json";

/// The bundled snapshot, in the models.dev shape.
pub const SNAPSHOT_JSON: &str = include_str!("../data/models-dev.json");

/// Loads the bundled snapshot.
///
/// # Errors
///
/// Returns an error only if the bundled data is broken, which the crate's
/// tests rule out.
pub fn bundled() -> Result<Catalog, CatalogError> {
    from_models_dev_str(SNAPSHOT_JSON, Some(SNAPSHOT_DATE))
}

/// Loads a catalog from JSON in the models.dev shape.
///
/// # Errors
///
/// Returns [`CatalogError::Json`] for invalid JSON, and otherwise the errors
/// of [`from_models_dev_value`].
pub fn from_models_dev_str(
    json: &str,
    snapshot_date: Option<&str>,
) -> Result<Catalog, CatalogError> {
    from_models_dev_value(serde_json::from_str(json)?, snapshot_date)
}

/// Loads a catalog from a parsed JSON value in the models.dev shape.
///
/// A provider's id is its `id` field, or its key when the field is missing,
/// and the same holds for a model. A model's name defaults to its id.
///
/// Entries whose models.dev `type` is set to anything but `chat`, such as
/// embedding, image or speech models, are skipped unless they set a Verona
/// `kind`: they are neither language models nor decision models.
///
/// # Errors
///
/// Returns [`CatalogError::Shape`] when the value is not an object of
/// providers, [`CatalogError::InvalidProvider`] when a provider entry has a
/// field of the wrong type, [`CatalogError::InvalidModel`] when a model entry
/// lacks its limits or has such a field, and the errors of [`Catalog::new`].
pub fn from_models_dev_value(
    value: Value,
    snapshot_date: Option<&str>,
) -> Result<Catalog, CatalogError> {
    let Value::Object(providers) = value else {
        return Err(CatalogError::Shape(
            "the top level must be an object of providers".to_owned(),
        ));
    };
    let mut models = Vec::new();
    for (provider_key, provider_value) in providers {
        let raw: RawProvider = serde_json::from_value(provider_value).map_err(|source| {
            CatalogError::InvalidProvider {
                provider: ProviderId::new(provider_key.as_str()),
                source: Escaped::line(source),
            }
        })?;
        let provider = ProviderId::new(raw.id.unwrap_or_else(|| provider_key.clone()));
        for (model_key, model_value) in raw.models {
            let raw_model: RawModel = serde_json::from_value(model_value).map_err(|source| {
                CatalogError::InvalidModel {
                    provider: provider_key.clone(),
                    model: model_key.clone(),
                    source: Escaped::line(source),
                }
            })?;
            if let Some(model) = raw_model.into_model(&provider, model_key) {
                models.push(model);
            }
        }
    }
    Catalog::new(snapshot_date.map(str::to_owned), models)
}

/// The models of `catalog` in the models.dev shape, keyed by provider and
/// model id. [`from_models_dev_value`] reads the same models from it, so an
/// override file can change a catalog from any source.
///
/// # Errors
///
/// When a model cannot be encoded.
pub(crate) fn to_models_dev_value(catalog: &Catalog) -> Result<Value, CatalogError> {
    let mut providers = BTreeMap::new();
    for provider in catalog.providers() {
        let models = catalog
            .provider_models(provider)
            .map(|model| {
                let raw = serde_json::to_value(RawModel::from(model))?;
                Ok((model.id.to_string(), raw))
            })
            .collect::<Result<_, CatalogError>>()?;
        let raw = RawProvider {
            id: Some(provider.to_string()),
            models,
        };
        providers.insert(provider.as_str(), raw);
    }
    Ok(serde_json::to_value(providers)?)
}

#[derive(Serialize, Deserialize)]
struct RawProvider {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    models: BTreeMap<String, Value>,
}

#[derive(Serialize, Deserialize)]
struct RawModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    model_type: Option<String>,
    #[serde(default)]
    kind: Option<ModelKind>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    tool_call: bool,
    #[serde(default)]
    structured_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caching: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    knowledge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deprecation_date: Option<String>,
    #[serde(default)]
    status: Option<ModelStatus>,
    #[serde(default)]
    modalities: Option<RawModalities>,
    limit: RawLimit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cost: Option<Pricing>,
}

#[derive(Serialize, Deserialize)]
struct RawModalities {
    #[serde(default)]
    input: Vec<Modality>,
    #[serde(default)]
    output: Vec<Modality>,
}

/// The `limit` object of models.dev, in the provider's billed tokens.
/// [`RawModel::into_model`] converts each count once.
#[derive(Serialize, Deserialize)]
struct RawLimit {
    context: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input: Option<u64>,
    output: u64,
}

/// Whether a provider that charges `cost` offers prompt caching, for an entry
/// that does not say so itself.
fn implied_caching(cost: Option<Pricing>) -> bool {
    cost.is_some_and(|cost| cost.cache_read.is_some())
}

/// The inverse of [`RawModel::into_model`].
impl From<&Model> for RawModel {
    fn from(model: &Model) -> Self {
        #[expect(
            clippy::unneeded_field_pattern,
            reason = "a new field must not compile until the entry has it too; the provider is the key above it"
        )]
        let Model {
            provider: _,
            id,
            aliases,
            name,
            kind,
            context_window,
            input_limit,
            output_limit,
            pricing,
            modalities,
            features,
            knowledge_cutoff,
            release_date,
            deprecation_date,
            status,
        } = model;
        Self {
            id: Some(id.to_string()),
            name: Some(name.clone()),
            model_type: None,
            kind: Some(*kind),
            aliases: aliases.clone(),
            reasoning: features.reasoning,
            tool_call: features.tools,
            structured_output: features.structured_output,
            // Left out where the price implies it, so that an override of the
            // price still decides it.
            caching: (features.caching != implied_caching(*pricing)).then_some(features.caching),
            knowledge: knowledge_cutoff.clone(),
            release_date: release_date.clone(),
            deprecation_date: deprecation_date.clone(),
            status: Some(status.clone()),
            modalities: Some(RawModalities {
                input: modalities.input.clone(),
                output: modalities.output.clone(),
            }),
            limit: RawLimit {
                context: context_window.get(),
                input: input_limit.map(BilledTokens::get),
                output: output_limit.get(),
            },
            cost: *pricing,
        }
    }
}

impl RawModel {
    fn into_model(self, provider: &ProviderId, key: String) -> Option<Model> {
        let kind = match (self.kind, self.model_type.as_deref()) {
            (Some(kind), _) => kind,
            (None, None | Some("chat")) => ModelKind::Llm,
            (None, Some(_)) => return None,
        };
        let id = self.id.unwrap_or(key);
        let caching = self.caching.unwrap_or_else(|| implied_caching(self.cost));
        Some(Model {
            provider: provider.clone(),
            name: self.name.unwrap_or_else(|| id.clone()),
            id: ModelId::new(id),
            aliases: self.aliases,
            kind,
            context_window: BilledTokens::new(self.limit.context),
            input_limit: self.limit.input.map(BilledTokens::new),
            output_limit: BilledTokens::new(self.limit.output),
            pricing: self.cost,
            modalities: self
                .modalities
                .map_or_else(Modalities::text, |raw| Modalities {
                    input: raw.input,
                    output: raw.output,
                }),
            features: Features {
                tools: self.tool_call,
                reasoning: self.reasoning,
                caching,
                structured_output: self.structured_output,
            },
            knowledge_cutoff: self.knowledge,
            release_date: self.release_date,
            deprecation_date: self.deprecation_date,
            status: self.status.unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::rate;
    use verona_model::id::ObjectRef;

    /// The date alone cannot order two changes made on one day, and an entry
    /// added by hand does not come with a new fetch.
    #[test]
    fn a_change_to_the_bundled_snapshot_records_its_time() {
        assert_eq!(
            (
                ObjectRef::of(SNAPSHOT_JSON.as_bytes()).to_string().as_str(),
                SNAPSHOT_CHANGED.as_unix_secs()
            ),
            (
                "blake3:037500dc9c8ded5a87880bc6914d09c274f3890a60fa8f486db87997a1b7971a",
                1_797_957_960
            ),
            "the data changed: set SNAPSHOT_CHANGED to the time of the change, then update both values here"
        );
    }

    #[test]
    fn bundled_snapshot_parses_with_its_date() {
        let catalog = bundled().unwrap();
        assert_eq!(catalog.snapshot_date(), Some(SNAPSHOT_DATE));
        assert!(catalog.len() > 40, "only {} models", catalog.len());
        assert_eq!(
            catalog
                .providers()
                .map(ProviderId::as_str)
                .collect::<Vec<_>>(),
            ["anthropic", "google", "openai"]
        );
        for model in catalog.models() {
            assert!(model.context_window > BilledTokens::ZERO, "{}", model.id);
            assert!(model.output_limit > BilledTokens::ZERO, "{}", model.id);
            assert!(model.output_limit <= model.context_window, "{}", model.id);
            assert_eq!(model.kind, ModelKind::Llm, "{}", model.id);
            assert!(model.pricing.is_some(), "{}", model.id);
        }
    }

    #[test]
    fn bundled_snapshot_has_current_anthropic_models() {
        let catalog = bundled().unwrap();
        for id in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
        ] {
            let model = catalog
                .get("anthropic", id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert!(model.features.tools && model.features.reasoning && model.features.caching);
            assert!(!model.is_deprecated(), "{id}");
        }
        let opus = Pricing {
            input: rate(4.0),
            output: rate(20.0),
            cache_read: Some(rate(0.2)),
            cache_write: Some(rate(5.0)),
        };
        let sonnet = Pricing {
            input: rate(2.0),
            output: rate(10.0),
            cache_read: Some(rate(0.1)),
            cache_write: Some(rate(2.5)),
        };
        for (id, name, pricing, released) in [
            ("claude-opus-5-6", "Claude Opus 5.6", opus, "2026-12-21"),
            (
                "claude-sonnet-5-6",
                "Claude Sonnet 5.6",
                sonnet,
                "2026-12-21",
            ),
            ("claude-opus-5-5", "Claude Opus 5.5", opus, "2026-09-22"),
        ] {
            let model = catalog.get("anthropic", id).unwrap();
            assert_eq!(model.name, name);
            assert_eq!(model.context_window.get(), 1_000_000, "{id}");
            assert_eq!(model.output_limit.get(), 128_000, "{id}");
            assert!(model.modalities.accepts(&Modality::Pdf), "{id}");
            assert_eq!(model.pricing, Some(pricing), "{id}");
            assert_eq!(model.release_date.as_deref(), Some(released), "{id}");
        }
    }

    #[test]
    fn bundled_snapshot_has_current_google_models() {
        let catalog = bundled().unwrap();
        for id in ["gemini-4-carbon", "gemini-4-neon", "gemini-3.5-flash-lite"] {
            let model = catalog
                .get("google", id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert!(model.features.tools && model.features.reasoning && model.features.caching);
            assert!(!model.is_deprecated(), "{id}");
        }
        let carbon = catalog.get("google", "gemini-4-carbon").unwrap();
        assert_eq!(carbon.context_window.get(), 1_048_576);
        assert_eq!(carbon.output_limit.get(), 32_768);
        assert!(carbon.modalities.accepts(&Modality::Video));
        assert!(carbon.modalities.accepts(&Modality::Audio));
        assert_eq!(
            carbon.pricing,
            Some(Pricing {
                input: rate(4.0),
                output: rate(20.0),
                cache_read: Some(rate(0.2)),
                cache_write: None,
            })
        );
        assert!(catalog.get("google", "gemini-embedding-2").is_none());
    }

    #[test]
    fn bundled_snapshot_has_current_openai_models() {
        let catalog = bundled().unwrap();
        for id in [
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-terra",
            "gpt-6-luna",
        ] {
            let model = catalog
                .get("openai", id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert!(model.features.tools && model.features.reasoning, "{id}");
            assert!(!model.is_deprecated(), "{id}");
        }
        let sol = catalog.get("openai", "gpt-6.2-sol").unwrap();
        assert_eq!(sol.input_limit, Some(BilledTokens::new(922_000)));
        assert!(catalog.get("openai", "gpt-4o").unwrap().is_deprecated());
        assert!(catalog.get("openai", "text-embedding-3-small").is_none());
    }

    #[test]
    fn unknown_fields_do_not_fail_the_load() {
        let json = r#"{
            "acme": {
                "id": "acme",
                "brand_new_provider_field": {"anything": [1, 2, 3]},
                "models": {
                    "rocket-1": {
                        "id": "rocket-1",
                        "limit": {"context": 1000, "output": 100, "future_limit": 5},
                        "cost": {"input": 1, "output": 2, "tiers": [{"input": 3}]},
                        "experimental": {"modes": {"fast": {}}},
                        "reasoning_options": [{"type": "toggle"}],
                        "modalities": {"input": ["text", "hologram"], "output": ["text"]},
                        "status": "sunsetting",
                        "a_field_from_2030": true
                    }
                }
            }
        }"#;
        let catalog = from_models_dev_str(json, None).unwrap();
        let model = catalog.get("acme", "rocket-1").unwrap();
        assert_eq!(model.name, "rocket-1");
        assert_eq!(model.context_window.get(), 1000);
        assert!(
            model
                .modalities
                .accepts(&Modality::Other("hologram".to_owned()))
        );
        assert_eq!(model.status, ModelStatus::Other("sunsetting".to_owned()));
        assert!(!model.features.caching);
        assert_eq!(catalog.snapshot_date(), None);
    }

    #[test]
    fn keys_stand_in_for_missing_ids() {
        let json = r#"{"acme": {"models": {"rocket-1": {"limit": {"context": 10, "output": 5}}}}}"#;
        let catalog = from_models_dev_str(json, None).unwrap();
        let model = catalog.get("acme", "rocket-1").unwrap();
        assert_eq!(model.provider.as_str(), "acme");
        assert_eq!(model.modalities, Modalities::text());
        assert_eq!(model.pricing, None);
    }

    #[test]
    fn non_language_models_are_skipped_unless_given_a_kind() {
        let json = r#"{"acme": {"models": {
            "chat-1": {"type": "chat", "limit": {"context": 10, "output": 5}},
            "embed-1": {"type": "embedding", "limit": {"context": 10, "output": 5}},
            "judge-1": {"type": "reranking", "kind": "decision", "limit": {"context": 10, "output": 5}}
        }}}"#;
        let catalog = from_models_dev_str(json, None).unwrap();
        assert_eq!(catalog.get("acme", "chat-1").unwrap().kind, ModelKind::Llm);
        assert!(catalog.get("acme", "embed-1").is_none());
        assert_eq!(
            catalog.get("acme", "judge-1").unwrap().kind,
            ModelKind::Decision
        );
    }

    #[test]
    fn bad_shapes_are_errors() {
        assert!(matches!(
            from_models_dev_str("[]", None),
            Err(CatalogError::Shape(_))
        ));
        assert!(matches!(
            from_models_dev_str("{", None),
            Err(CatalogError::Json(_))
        ));
        assert!(matches!(
            from_models_dev_str(r#"{"acme": {"models": []}}"#, None),
            Err(CatalogError::InvalidProvider { ref provider, .. }) if provider.as_str() == "acme"
        ));
        let missing_limit = r#"{"acme": {"models": {"m": {"name": "M"}}}}"#;
        assert!(matches!(
            from_models_dev_str(missing_limit, None),
            Err(CatalogError::InvalidModel { ref provider, ref model, .. }) if provider == "acme" && model == "m"
        ));
    }
}
