//! Catalog types: limits, pricing, modalities, feature flags, dates, and the
//! [`Catalog`] that looks models up by provider and model id.
//!
//! Owned by #55: Model catalog types and bundled snapshot.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use verona_types::{BilledTokens, ModelId, ModelIdParts, ProviderId, UsdPerMTok, escape::Escaped};

use crate::anthropic::ModelCapabilities;

/// What a model is used for: the kind of a catalog model, and the kind of
/// model a role needs.
///
/// A role in `verona-roles` names the kind it needs, and its resolver checks
/// that the chosen model is of that kind.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    /// A general language model that takes a conversation, produces content
    /// and can drive the agent loop.
    #[default]
    Llm,
    /// A decision model: a model used to answer a narrow, structured
    /// question, such as a classification, rather than to drive the loop.
    Decision,
}

impl fmt::Display for ModelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Llm => "llm",
            Self::Decision => "decision",
        })
    }
}

/// A kind of input or output a model accepts or produces.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Modality {
    /// Plain text.
    Text,
    /// Images.
    Image,
    /// Audio.
    Audio,
    /// Video.
    Video,
    /// PDF documents.
    Pdf,
    /// A modality this catalog does not know, kept by name.
    Other(String),
}

impl Modality {
    /// Returns the models.dev name of the modality.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Pdf => "pdf",
            Self::Other(name) => name,
        }
    }
}

impl From<String> for Modality {
    fn from(name: String) -> Self {
        match name.as_str() {
            "text" => Self::Text,
            "image" => Self::Image,
            "audio" => Self::Audio,
            "video" => Self::Video,
            "pdf" => Self::Pdf,
            _ => Self::Other(name),
        }
    }
}

impl From<Modality> for String {
    fn from(modality: Modality) -> Self {
        match modality {
            Modality::Other(name) => name,
            known => known.as_str().to_owned(),
        }
    }
}

impl fmt::Display for Modality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The modalities a model accepts and produces.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modalities {
    /// What the model accepts.
    pub input: Vec<Modality>,
    /// What the model produces.
    pub output: Vec<Modality>,
}

impl Modalities {
    /// Text in, text out.
    #[must_use]
    pub fn text() -> Self {
        Self {
            input: vec![Modality::Text],
            output: vec![Modality::Text],
        }
    }

    /// Whether the model accepts `modality` as input.
    #[must_use]
    pub fn accepts(&self, modality: &Modality) -> bool {
        self.input.contains(modality)
    }
}

/// Prices in US dollars per million tokens.
///
/// Each rate is finite and not negative, so a catalog that holds any other
/// price fails to load. Each serializes as the bare number, as models.dev
/// writes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    /// Price of uncached input tokens.
    pub input: UsdPerMTok,
    /// Price of output tokens, including reasoning tokens.
    pub output: UsdPerMTok,
    /// Price of input tokens read from the prompt cache, when the provider
    /// prices them separately.
    pub cache_read: Option<UsdPerMTok>,
    /// Price of input tokens written to the prompt cache, when the provider
    /// prices them separately.
    pub cache_write: Option<UsdPerMTok>,
}

/// A rate for tests, which must be finite and not negative.
#[cfg(test)]
pub(crate) const fn rate(usd_per_mtok: f64) -> UsdPerMTok {
    UsdPerMTok::new(usd_per_mtok).expect("a test rate is finite and not negative")
}

/// What a model supports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent capability that the catalog reports"
)]
pub struct Features {
    /// The model can call tools.
    pub tools: bool,
    /// The model can reason before it answers.
    pub reasoning: bool,
    /// The provider offers prompt caching for the model.
    pub caching: bool,
    /// The model can be held to a JSON schema for its output.
    pub structured_output: bool,
}

/// Where a model is in its lifecycle.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum ModelStatus {
    /// Generally available. models.dev leaves the status out for these.
    #[default]
    Stable,
    /// An alpha release.
    Alpha,
    /// A beta release.
    Beta,
    /// Deprecated by the provider.
    Deprecated,
    /// A status this catalog does not know, kept by name.
    Other(String),
}

impl ModelStatus {
    /// Returns the models.dev name of the status.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stable => "stable",
            Self::Alpha => "alpha",
            Self::Beta => "beta",
            Self::Deprecated => "deprecated",
            Self::Other(name) => name,
        }
    }
}

impl From<String> for ModelStatus {
    fn from(name: String) -> Self {
        match name.as_str() {
            "stable" => Self::Stable,
            "alpha" => Self::Alpha,
            "beta" => Self::Beta,
            "deprecated" => Self::Deprecated,
            _ => Self::Other(name),
        }
    }
}

impl From<ModelStatus> for String {
    fn from(status: ModelStatus) -> Self {
        match status {
            ModelStatus::Other(name) => name,
            known => known.as_str().to_owned(),
        }
    }
}

/// One model of one provider.
///
/// Dates are strings as models.dev writes them: `YYYY-MM-DD`, or `YYYY-MM`
/// where only the month is known.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// The provider that serves the model.
    pub provider: ProviderId,
    /// The id sent to the provider's API.
    pub id: ModelId,
    /// Other names that resolve to this model within its provider.
    pub aliases: Vec<String>,
    /// A display name.
    pub name: String,
    /// What the model is used for.
    pub kind: ModelKind,
    /// The context window in the provider's billed tokens: input and output
    /// together.
    pub context_window: BilledTokens,
    /// The most input tokens, when the provider caps input below the context
    /// window.
    pub input_limit: Option<BilledTokens>,
    /// The most output tokens in one response.
    pub output_limit: BilledTokens,
    /// Prices per million tokens, when known.
    pub pricing: Option<Pricing>,
    /// What the model accepts and produces.
    pub modalities: Modalities,
    /// What the model supports.
    pub features: Features,
    /// The training-data cutoff.
    pub knowledge_cutoff: Option<String>,
    /// When the model was released.
    pub release_date: Option<String>,
    /// When the provider retires or retired the model.
    pub deprecation_date: Option<String>,
    /// Where the model is in its lifecycle.
    pub status: ModelStatus,
}

/// Image and PDF inputs declared by a catalog entry, independent of any
/// adapter's fallback for an unknown model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaInputs {
    /// The model accepts images.
    pub images: bool,
    /// The model accepts PDFs.
    pub pdfs: bool,
}

impl Model {
    /// The media modalities declared for input, regardless of output types.
    #[must_use]
    pub fn media_inputs(&self) -> MediaInputs {
        MediaInputs {
            images: self.modalities.accepts(&Modality::Image),
            pdfs: self.modalities.accepts(&Modality::Pdf),
        }
    }

    /// Whether the provider has deprecated the model.
    #[must_use]
    pub fn is_deprecated(&self) -> bool {
        self.status == ModelStatus::Deprecated || self.deprecation_date.is_some()
    }

    /// Whether the model can take part in a session with these limits.
    pub(crate) fn has_usable_limits(&self) -> bool {
        self.context_window > BilledTokens::ZERO
            && self.input_limit != Some(BilledTokens::ZERO)
            && self.output_limit > BilledTokens::ZERO
            && self.output_limit <= self.context_window
    }
}

/// Errors from building or loading a catalog.
///
/// The text of a feed, a saved catalog or an override file can reach these
/// messages and serde's. Both show it through [`Escaped::line`], so that it
/// cannot add a line or control a terminal (#1354). The fields keep names as
/// they are.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// The input is not valid JSON.
    #[error("catalog JSON is invalid")]
    Json(#[source] Escaped<serde_json::Error>),

    /// The JSON is valid but not in the models.dev shape.
    #[error("catalog JSON has the wrong shape: {}", Escaped::line(.0))]
    Shape(String),

    /// One provider entry could not be read.
    #[error("provider {} is invalid", Escaped::line(provider))]
    InvalidProvider {
        /// The provider key.
        provider: ProviderId,
        /// What was wrong with the entry.
        source: Escaped<serde_json::Error>,
    },

    /// One model entry could not be read.
    #[error(
        "model {}/{} is invalid",
        Escaped::line(provider),
        Escaped::line(model)
    )]
    InvalidModel {
        /// The provider key.
        provider: String,
        /// The model key.
        model: String,
        /// What was wrong with the entry.
        source: Escaped<serde_json::Error>,
    },

    /// Two entries have the same provider and model id.
    #[error(
        "model {}/{} appears more than once",
        Escaped::line(provider),
        Escaped::line(model)
    )]
    DuplicateModel {
        /// The provider.
        provider: ProviderId,
        /// The repeated model id.
        model: ModelId,
    },

    /// An alias names another model's id or another model's alias.
    #[error(
        "alias {} of {}/{} is already taken",
        Escaped::line(alias),
        Escaped::line(provider),
        Escaped::line(model)
    )]
    AliasConflict {
        /// The provider.
        provider: ProviderId,
        /// The model that declared the alias.
        model: ModelId,
        /// The alias.
        alias: String,
    },

    /// An override gives a model limits that no session can use.
    #[error(
        "the token limits of model {}/{} are not usable: each limit must be at least 1, and the \
         output limit cannot exceed the context window",
        Escaped::line(provider),
        Escaped::line(model)
    )]
    UnusableLimits {
        /// The provider.
        provider: ProviderId,
        /// The model.
        model: ModelId,
    },

    /// An override file could not be read. The caller knows the path and says
    /// it where that is safe: a client of `verona serve` can get this message.
    #[error("the override file cannot be read")]
    Io(#[source] std::io::Error),
}

impl From<serde_json::Error> for CatalogError {
    fn from(source: serde_json::Error) -> Self {
        Self::Json(Escaped::line(source))
    }
}

/// A set of models, looked up by provider and model id or alias.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalog {
    snapshot_date: Option<String>,
    models: BTreeMap<ProviderId, BTreeMap<ModelId, Model>>,
    /// Each provider's aliases, mapped to the ids of the models that declare
    /// them.
    aliases: BTreeMap<ProviderId, BTreeMap<ModelId, ModelId>>,
}

impl Catalog {
    /// Builds a catalog from `models`.
    ///
    /// `snapshot_date` records when the data was taken, for a catalog built
    /// from a snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::DuplicateModel`] if two models share a provider
    /// and id, and [`CatalogError::AliasConflict`] if an alias names another
    /// model of the same provider or another model's alias.
    pub fn new(
        snapshot_date: Option<String>,
        models: impl IntoIterator<Item = Model>,
    ) -> Result<Self, CatalogError> {
        let mut catalog = Self {
            snapshot_date,
            ..Self::default()
        };
        for model in models {
            let by_id = catalog.models.entry(model.provider.clone()).or_default();
            if by_id.contains_key(&model.id) {
                return Err(CatalogError::DuplicateModel {
                    provider: model.provider,
                    model: model.id,
                });
            }
            by_id.insert(model.id.clone(), model);
        }
        catalog.index_aliases()?;
        Ok(catalog)
    }

    fn index_aliases(&mut self) -> Result<(), CatalogError> {
        for (provider, by_id) in &self.models {
            let mut index = BTreeMap::new();
            for model in by_id.values() {
                for alias in &model.aliases {
                    let taken_by_id =
                        by_id.contains_key(alias.as_str()) && alias != model.id.as_str();
                    let alias_id = ModelId::new(alias.as_str());
                    if taken_by_id || index.insert(alias_id, model.id.clone()).is_some() {
                        return Err(CatalogError::AliasConflict {
                            provider: provider.clone(),
                            model: model.id.clone(),
                            alias: alias.clone(),
                        });
                    }
                }
            }
            if !index.is_empty() {
                self.aliases.insert(provider.clone(), index);
            }
        }
        Ok(())
    }

    /// Looks up a model by provider and by model id or alias. An id match
    /// wins over an alias.
    ///
    /// Pass a [`ProviderId`] and a [`ModelId`] where you hold them, so that
    /// swapped arguments do not compile. Either may also be a `&str`, such as
    /// a literal.
    #[must_use]
    pub fn get<P, M>(&self, provider: &P, model: &M) -> Option<&Model>
    where
        ProviderId: Borrow<P>,
        ModelId: Borrow<M>,
        P: Ord + ?Sized,
        M: Ord + ?Sized,
    {
        let by_id = self.models.get(provider)?;
        by_id.get(model).or_else(|| {
            let id = self.aliases.get(provider)?.get(model)?;
            by_id.get::<ModelId>(id)
        })
    }

    /// How long `provider` keeps prompts and output to serve `model`, unless
    /// it has approved the organization to use the model without (#1258).
    ///
    /// Zero means that an organization with zero data retention can use the
    /// model. `None` means that there is no record, so nothing is known. The
    /// model need not be in this catalog.
    ///
    /// The records come from the provider's documentation and are part of
    /// Verona, not of the catalog data. So a refreshed catalog and one that an
    /// older session froze both have them. Only Claude models have a record
    /// ([`ModelCapabilities`]). A Covered Model keeps its period with every
    /// provider that offers it. That any other model needs none is
    /// Anthropic's statement about its own API, not about another provider's.
    #[must_use]
    pub fn data_retention(&self, provider: &ProviderId, model: &ModelId) -> Option<Duration> {
        let id = self.get(provider, model).map_or(model, |found| &found.id);
        let period = ModelCapabilities::for_model(id.as_str())?.data_retention;
        (!period.is_zero() || provider.as_str() == ProviderId::ANTHROPIC).then_some(period)
    }

    /// When the snapshot this catalog was built from was taken, if it was
    /// built from one.
    #[must_use]
    pub fn snapshot_date(&self) -> Option<&str> {
        self.snapshot_date.as_deref()
    }

    /// The providers with at least one model, in id order.
    pub fn providers(&self) -> impl Iterator<Item = &ProviderId> {
        self.models.keys()
    }

    /// Every model, ordered by provider and then id.
    pub fn models(&self) -> impl Iterator<Item = &Model> {
        self.models.values().flat_map(BTreeMap::values)
    }

    /// The models of one provider, in id order.
    ///
    /// `provider` is a [`ProviderId`], or a `&str` such as a literal.
    pub fn provider_models<P>(&self, provider: &P) -> impl Iterator<Item = &Model>
    where
        ProviderId: Borrow<P>,
        P: Ord + ?Sized,
    {
        self.models
            .get(provider)
            .into_iter()
            .flat_map(BTreeMap::values)
    }

    /// The newest model of each Claude model line that `provider` offers, by
    /// the name of the line, such as `opus` (#1371).
    ///
    /// The model with the latest release date is the newest. Of two that came
    /// out on one day it is the one with the higher version, and then the one
    /// whose id has no snapshot date. A model without a release date comes
    /// after all that have one.
    ///
    /// Leaves out deprecated models, so a line can be missing. It also leaves
    /// out an id that has more than a line and a version, such as a preview or
    /// a variant with another price, because the name of the line does not say
    /// that.
    #[must_use]
    pub fn newest_claude_models<P>(&self, provider: &P) -> BTreeMap<&str, &Model>
    where
        ProviderId: Borrow<P>,
        P: Ord + ?Sized,
    {
        let mut newest = BTreeMap::new();
        for model in self.provider_models(provider) {
            let id = ModelIdParts::parse(model.id.as_str());
            let Some(claude) = id.claude() else { continue };
            let (Some(line), Some(version)) = (claude.line(), claude.version()) else {
                continue;
            };
            if model.is_deprecated() {
                continue;
            }
            // By length and then by text puts each number of a version in
            // numeric order.
            let version: Vec<_> = version
                .split(['-', '.'])
                .map(|number| (number.len(), number))
                .collect();
            let rank = (
                model.release_date.as_deref(),
                version,
                id.suffix().is_empty(),
            );
            let best = newest.entry(line).or_insert_with(|| (rank.clone(), model));
            if rank > best.0 {
                *best = (rank, model);
            }
        }
        newest
            .into_iter()
            .map(|(line, (_, model))| (line, model))
            .collect()
    }

    /// The number of models.
    #[must_use]
    pub fn len(&self) -> usize {
        self.models.values().map(BTreeMap::len).sum()
    }

    /// Whether the catalog has no models.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn model(provider: &str, id: &str, aliases: &[&str]) -> Model {
        Model {
            provider: provider.into(),
            id: id.into(),
            aliases: aliases.iter().map(ToString::to_string).collect(),
            name: id.to_owned(),
            kind: ModelKind::Llm,
            context_window: BilledTokens::new(1000),
            input_limit: None,
            output_limit: BilledTokens::new(100),
            pricing: None,
            modalities: Modalities::text(),
            features: Features::default(),
            knowledge_cutoff: None,
            release_date: None,
            deprecation_date: None,
            status: ModelStatus::Stable,
        }
    }

    #[test]
    fn limits_keep_their_bare_number_form() {
        let mut limited = model("p", "m-1", &[]);
        limited.input_limit = Some(BilledTokens::new(900));
        let json = serde_json::to_value(&limited).unwrap();
        assert_eq!(json["context_window"], 1000);
        assert_eq!(json["input_limit"], 900);
        assert_eq!(json["output_limit"], 100);
        assert_eq!(serde_json::from_value::<Model>(json).unwrap(), limited);
        let unlimited = serde_json::to_value(model("p", "m-2", &[])).unwrap();
        assert_eq!(unlimited.get("input_limit"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn lookup_by_id_and_alias() {
        let catalog = Catalog::new(
            None,
            [
                model("p", "m-1", &["m"]),
                model("p", "m-2", &[]),
                model("q", "m", &[]),
            ],
        )
        .unwrap();
        assert_eq!(catalog.len(), 3);
        assert_eq!(catalog.get("p", "m-1").unwrap().id.as_str(), "m-1");
        assert_eq!(catalog.get("p", "m").unwrap().id.as_str(), "m-1");
        assert_eq!(catalog.get("q", "m").unwrap().id.as_str(), "m");
        assert!(catalog.get("q", "m-1").is_none());
        assert!(catalog.get("r", "m").is_none());
        assert_eq!(catalog.provider_models("p").count(), 2);
        assert_eq!(
            catalog
                .providers()
                .map(ProviderId::as_str)
                .collect::<Vec<_>>(),
            ["p", "q"]
        );
    }

    #[test]
    fn lookup_by_typed_ids_and_alias() {
        let catalog =
            Catalog::new(None, [model("p", "m-1", &["m"]), model("q", "m", &[])]).unwrap();
        let p = ProviderId::new("p");
        let q = ProviderId::new("q");
        let found = |provider: &ProviderId, model: &str| {
            catalog
                .get(provider, &ModelId::new(model))
                .map(|found| found.id.as_str())
        };
        assert_eq!(found(&p, "m-1"), Some("m-1"));
        assert_eq!(found(&p, "m"), Some("m-1"), "an alias finds its model");
        assert_eq!(found(&q, "m"), Some("m"), "aliases stay within a provider");
        assert_eq!(found(&q, "m-1"), None);
        assert_eq!(found(&ProviderId::new("r"), "m"), None);
        assert_eq!(catalog.provider_models(&p).count(), 1);
        assert_eq!(catalog.provider_models(&ProviderId::new("r")).count(), 0);
    }

    /// What [`Catalog::newest_claude_models`] finds among `models` of the
    /// provider `p`, each an id and a release date.
    fn newest(models: &[(&str, Option<&str>)]) -> Vec<(String, String)> {
        let models = models.iter().map(|(id, released)| {
            let mut model = model("p", id, &[]);
            model.release_date = released.map(str::to_owned);
            model
        });
        lines(&Catalog::new(None, models).unwrap(), "p")
    }

    fn lines(catalog: &Catalog, provider: &str) -> Vec<(String, String)> {
        let newest = catalog.newest_claude_models(provider).into_iter();
        newest
            .map(|(line, model)| (line.to_owned(), model.id.to_string()))
            .collect()
    }

    fn line(line: &str, id: &str) -> (String, String) {
        (line.to_owned(), id.to_owned())
    }

    #[test]
    fn the_bundled_catalog_has_a_newest_model_of_each_claude_line() {
        let bundled = crate::snapshot::bundled().unwrap();
        assert_eq!(
            lines(&bundled, "anthropic"),
            [
                line("fable", "claude-fable-5-2"),
                line("haiku", "claude-haiku-5-5"),
                line("opus", "claude-opus-5-6"),
                line("sonnet", "claude-sonnet-5-6"),
            ]
        );
        assert_eq!(lines(&bundled, "openai"), []);
        assert_eq!(lines(&bundled, "missing"), []);
    }

    #[test]
    fn the_newest_claude_model_has_the_latest_release_date_and_then_the_highest_version() {
        // A model with a lower version can come out after one with a higher one.
        let dates = [
            ("claude-opus-5", Some("2026-07")),
            ("claude-opus-4-9", Some("2026-07-24")),
            ("claude-opus-4-8", Some("2026-05-28")),
        ];
        assert_eq!(newest(&dates), [line("opus", "claude-opus-4-9")]);
        // Text order would choose the first of each group.
        let day = Some("2026-07-24");
        let versions = [
            ("claude-opus-5-9", day),
            ("claude-opus-5-10", day),
            ("claude-opus-5", day),
            ("claude-3-5-sonnet-20241022", day),
            ("claude-3-10-sonnet-20241022", day),
        ];
        assert_eq!(
            newest(&versions),
            [
                line("opus", "claude-opus-5-10"),
                line("sonnet", "claude-3-10-sonnet-20241022"),
            ]
        );
        for undated in ["claude-haiku-4-5", "claude-haiku-4.5"] {
            let same = [
                ("claude-haiku-4-5-20251001", day),
                ("claude-haiku-4-5-latest", day),
                (undated, day),
            ];
            assert_eq!(newest(&same), [line("haiku", undated)]);
        }
        let unknown = [("claude-opus-9", None), ("claude-opus-4", Some("2025"))];
        assert_eq!(newest(&unknown), [line("opus", "claude-opus-4")]);
        assert_eq!(newest(&unknown[..1]), [line("opus", "claude-opus-9")]);
    }

    #[test]
    fn a_deprecated_model_or_a_variant_is_not_the_newest_of_its_line() {
        let mut deprecated = model("p", "claude-opus-5-6", &[]);
        deprecated.status = ModelStatus::Deprecated;
        let mut retires = model("p", "claude-opus-5-5", &[]);
        retires.deprecation_date = Some("2027-01-01".to_owned());
        let left = model("p", "claude-opus-5", &[]);
        let catalog = Catalog::new(None, [deprecated.clone(), retires.clone(), left]).unwrap();
        assert_eq!(lines(&catalog, "p"), [line("opus", "claude-opus-5")]);
        let catalog = Catalog::new(None, [deprecated, retires]).unwrap();
        assert_eq!(lines(&catalog, "p"), []);

        let day = Some("2026-07-24");
        let variants = [
            ("claude-opus-5", day),
            ("claude-opus-5-6-fast", Some("2026-12-24")),
            ("claude-opus-latest", Some("2026-12-24")),
            ("claude-mythos-preview", day),
            ("claude-2.1", day),
            ("gpt-5", day),
        ];
        assert_eq!(newest(&variants), [line("opus", "claude-opus-5")]);
    }

    #[test]
    fn data_retention_comes_from_the_provider_documentation_and_not_the_catalog_data() {
        const DAYS_30: Option<Duration> = Some(Duration::from_hours(720));
        let anthropic = ProviderId::from(ProviderId::ANTHROPIC);
        let bundled = crate::snapshot::bundled().unwrap();
        // A catalog without these models still knows the rule for them.
        for catalog in [&bundled, &Catalog::default()] {
            let of = |model: &str| catalog.data_retention(&anthropic, &ModelId::from(model));
            for covered in [
                "claude-opus-5-6",
                "claude-fable-5-2",
                "claude-fable-5-1",
                "claude-fable-5",
                "claude-mythos-5-2",
                "claude-mythos-5-1",
                "claude-mythos-5",
            ] {
                assert_eq!(of(covered), DAYS_30, "{covered}");
            }
            for other in ["claude-opus-5-5", "claude-sonnet-5-6", "claude-haiku-5-5"] {
                assert_eq!(of(other), Some(Duration::ZERO), "{other}");
            }
            assert_eq!(of("claude-future-9"), None);
        }
        for model in bundled.provider_models(&anthropic) {
            let record = bundled.data_retention(&anthropic, &model.id);
            assert!(record.is_some(), "{} has no record", model.id);
        }
    }

    #[test]
    fn another_provider_has_only_the_record_of_a_covered_model() {
        let catalog = Catalog::new(None, [model("cloud", "claude-opus-5-6", &["best"])]).unwrap();
        let of = |provider: &str, model: &str| {
            catalog.data_retention(&ProviderId::new(provider), &ModelId::new(model))
        };
        let days_30 = Some(Duration::from_hours(720));
        assert_eq!(of("cloud", "us.anthropic.claude-opus-5-6-v1:0"), days_30);
        assert_eq!(of("cloud", "best"), days_30, "an alias finds its model");
        assert_eq!(of("cloud", "us.anthropic.claude-sonnet-5-6"), None);
        assert_eq!(of("openai", "gpt-6.2-astra"), None);
    }

    #[test]
    fn duplicate_model_is_an_error() {
        let err = Catalog::new(None, [model("p", "m", &[]), model("p", "m", &[])]).unwrap_err();
        assert!(matches!(err, CatalogError::DuplicateModel { .. }));
    }

    #[test]
    fn error_messages_escape_names_and_the_fields_keep_them() {
        const NAME: &str = "é\u{1b}\u{202e}\nForged line";
        const SHOWN: &str = r"é\u001B\u202E\nForged line";

        let twice = [model(NAME, NAME, &[]), model(NAME, NAME, &[])];
        let duplicate = Catalog::new(None, twice).unwrap_err();
        assert_eq!(
            duplicate.to_string(),
            format!("model {SHOWN}/{SHOWN} appears more than once")
        );
        assert!(
            matches!(&duplicate, CatalogError::DuplicateModel { provider, model }
                if provider.as_str() == NAME && model.as_str() == NAME)
        );

        let shared = [model(NAME, "a", &[NAME]), model(NAME, NAME, &[])];
        assert_eq!(
            Catalog::new(None, shared).unwrap_err().to_string(),
            format!("alias {SHOWN} of {SHOWN}/a is already taken")
        );
        let shared = [model("p", NAME, &["x"]), model("p", "z", &["x"])];
        assert_eq!(
            Catalog::new(None, shared).unwrap_err().to_string(),
            format!("alias x of p/{SHOWN} is already taken")
        );

        let unusable = CatalogError::UnusableLimits {
            provider: NAME.into(),
            model: NAME.into(),
        };
        assert!(unusable.to_string().starts_with(&format!(
            "the token limits of model {SHOWN}/{SHOWN} are not usable"
        )));
    }

    #[test]
    fn alias_conflicts_are_errors() {
        let err = Catalog::new(None, [model("p", "a", &["b"]), model("p", "b", &[])]).unwrap_err();
        assert!(matches!(err, CatalogError::AliasConflict { ref alias, .. } if alias == "b"));

        let err =
            Catalog::new(None, [model("p", "a", &["x"]), model("p", "b", &["x"])]).unwrap_err();
        assert!(matches!(err, CatalogError::AliasConflict { ref alias, .. } if alias == "x"));

        // A model may list its own id, and two providers may share an alias.
        let catalog = Catalog::new(
            None,
            [model("p", "a", &["a", "x"]), model("q", "b", &["x"])],
        )
        .unwrap();
        assert_eq!(catalog.get("q", "x").unwrap().id.as_str(), "b");
    }

    #[test]
    fn modality_and_status_round_trip_unknown_names() {
        let modalities: Vec<Modality> = serde_json::from_str(r#"["text","pdf","smell"]"#).unwrap();
        assert_eq!(
            modalities,
            [
                Modality::Text,
                Modality::Pdf,
                Modality::Other("smell".to_owned())
            ]
        );
        assert_eq!(
            serde_json::to_string(&modalities).unwrap(),
            r#"["text","pdf","smell"]"#
        );

        let status: ModelStatus = serde_json::from_str(r#""deprecated""#).unwrap();
        assert_eq!(status, ModelStatus::Deprecated);
        let status: ModelStatus = serde_json::from_str(r#""sunset""#).unwrap();
        assert_eq!(status, ModelStatus::Other("sunset".to_owned()));
    }

    #[test]
    fn model_serializes_and_deserializes() {
        let original = model("p", "m", &["alias"]);
        let json = serde_json::to_string(&original).unwrap();
        let back: Model = serde_json::from_str(&json).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn a_negative_price_cannot_be_read() {
        for output in [json!(-1), json!(-0.5), json!(-1e-300)] {
            let read = serde_json::from_value::<Pricing>(json!({"input": 1, "output": output}));
            assert!(read.is_err(), "{output}");
        }
        let error = serde_json::from_value::<Pricing>(json!({"input": -2, "output": 1}))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "expected a finite, non-negative number of US dollars per million tokens, not -2"
            ),
            "{error}"
        );
    }
}
