//! The model catalog that a new session uses, and what the CLI says about it
//! (#1265, #1391).

use super::providers::chat::Clients;
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf};
use verona_catalog::{
    model::{Catalog, CatalogError},
    overrides::{Change, ModelChange, Overridden, Overrides},
    refresh::{CatalogCache, Loaded, Source},
    snapshot::SNAPSHOT_DATE,
};
use verona_config::paths::StorageLayout;
use verona_roles::resolve::SkipReason;
use verona_types::{ModelId, ProviderId, error::ErrorChain};

/// The model catalog that a new session uses. Every command that needs one gets
/// it from [`load`], so that all of them see the same one.
pub(crate) struct Current {
    /// The saved or the bundled catalog, with the models of the host's
    /// `chat_completions` and then the user's overrides on top.
    pub(crate) catalog: Catalog,
    source: Source,
    passed_over: Option<String>,
    overrides: Option<Applied>,
    pub(crate) missing: Missing,
}

/// The user's override file, and what it did to the catalog.
struct Applied {
    file: PathBuf,
    changes: Vec<ModelChange>,
    unused: Vec<String>,
}

/// Why there is no catalog. The message has no path, because a client of
/// `verona serve` can get it. A command adds the file with
/// [`with_file`](Self::with_file).
#[derive(Debug, thiserror::Error)]
pub(crate) enum LoadError {
    /// The bundled catalog is broken.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The user's override file cannot be read, or it does not fit the catalog.
    #[error("cannot use the model catalog overrides in the user's models.json")]
    Overrides { file: PathBuf, source: CatalogError },
}

impl LoadError {
    /// Names the file at fault, for a person who runs a command.
    pub(crate) fn with_file(self) -> anyhow::Error {
        let place = match &self {
            Self::Overrides { file, .. } => Some(format!("reading {}", file.display())),
            Self::Catalog(_) => None,
        };
        let error = anyhow::Error::new(self);
        match place {
            Some(place) => error.context(place),
            None => error,
        }
    }
}

/// Loads the catalog that a new session uses now. A resumed session keeps the
/// one that it recorded.
///
/// The overrides come from one fixed file in the user's configuration
/// directory, so a checkout can neither supply nor redirect them.
pub(crate) fn load(layout: &StorageLayout, chat: &Clients) -> Result<Current, LoadError> {
    let mut loaded = CatalogCache::new(layout.cache_dir()).load()?;
    loaded.catalog = chat.catalog(loaded.catalog)?;
    let file = layout.model_overrides_file();
    let applied = Overrides::read(&file)
        .and_then(|found| found.map(|o| o.apply(&loaded.catalog)).transpose())
        .map_err(|source| LoadError::Overrides {
            file: file.clone(),
            source,
        })?;
    Ok(Current::new(loaded, applied.map(|done| (file, done))))
}

impl Current {
    /// The bundled catalog alone, for a host without any directory for the
    /// user's files.
    pub(crate) fn bundled() -> Result<Self, CatalogError> {
        Ok(Self::new(Loaded::bundled()?, None))
    }

    fn new(loaded: Loaded, overrides: Option<(PathBuf, Overridden)>) -> Self {
        let saved = loaded.has_saved();
        let passed_over = loaded.passed_over.as_ref();
        let passed_over = passed_over.map(|reason| ErrorChain::new(reason).to_string());
        let (catalog, overrides) = match overrides {
            Some((file, done)) => {
                let applied = Applied {
                    file,
                    changes: done.changes,
                    unused: done.unused,
                };
                (done.catalog, Some(applied))
            }
            None => (loaded.catalog, None),
        };
        let removed = overrides.iter().flat_map(|applied| &applied.changes);
        let removed = removed
            .filter(|change| matches!(change.change, Change::Removed))
            .map(|change| (change.provider.clone(), change.model.clone()))
            .collect();
        Self {
            catalog,
            source: loaded.source,
            passed_over,
            overrides,
            missing: Missing { saved, removed },
        }
    }

    /// Whether there is a saved catalog that is not in use.
    pub(crate) fn passed_over(&self) -> bool {
        self.passed_over.is_some()
    }

    /// Says which catalog a new session uses, which file changes it, and why it
    /// is not the saved one if that was passed over.
    pub(crate) fn in_use(&self) -> String {
        let mut text = match self.source {
            Source::Bundled => format!("the bundled model catalog of {SNAPSHOT_DATE}"),
            Source::Cached | Source::Fetched => "the saved model catalog".to_owned(),
        };
        if let Some(applied) = &self.overrides {
            text = format!("{text} with the overrides in {}", applied.file.display());
        }
        match &self.passed_over {
            Some(reason) => format!("{text}. Passed over the saved one: {reason}"),
            None => text,
        }
    }

    /// The same for a JSON answer, with each change that the file makes.
    pub(crate) fn json(&self) -> Value {
        let overrides = self.overrides.as_ref().map(|applied| {
            let file = applied.file.display().to_string();
            json!({"file": file, "changes": applied.changes, "unused": applied.unused})
        });
        json!({"source": self.source, "passed_over": self.passed_over, "overrides": overrides})
    }

    /// What the user's file changes, in one line. `None` without a file.
    pub(crate) fn changes(&self) -> Option<String> {
        let applied = self.overrides.as_ref()?;
        let file = applied.file.display();
        if applied.changes.is_empty() {
            return Some(format!("{file} changes no model."));
        }
        let changes: Vec<_> = applied
            .changes
            .iter()
            .map(|change| {
                let model = format!("{}/{}", change.provider, change.model);
                match &change.change {
                    Change::Added => format!("adds {model}"),
                    Change::Changed { fields } => {
                        format!("changes {model} ({})", fields.join(", "))
                    }
                    Change::Removed => format!("removes {model}"),
                }
            })
            .collect();
        Some(format!("{file} {}.", changes.join(", ")))
    }

    /// Names the entries of the user's file that do nothing.
    pub(crate) fn unused(&self) -> Option<String> {
        let applied = self.overrides.as_ref()?;
        (!applied.unused.is_empty()).then(|| {
            format!(
                "Entries in {} have no effect, because the catalog lacks the model or Verona \
                 does not read the key: {}.",
                applied.file.display(),
                applied.unused.join(", ")
            )
        })
    }
}

/// Why the catalog in use can lack a model, for the advice in an error.
#[derive(Clone, Debug, Default)]
pub(crate) struct Missing {
    /// [`Loaded::has_saved`]
    saved: bool,
    /// The models that the user's override file removes, each under its
    /// provider. Another provider can have a model with the same ID.
    removed: BTreeSet<(ProviderId, ModelId)>,
}

impl Missing {
    /// What to do about a role that no provider can serve, when one of
    /// `reasons` is a model that the catalog lacks. Each comes with the provider
    /// that was skipped.
    pub(crate) fn advice<'a>(
        &self,
        reasons: impl IntoIterator<Item = (&'a ProviderId, &'a SkipReason)>,
    ) -> Option<&'static str> {
        let mut unknown = false;
        for (provider, reason) in reasons {
            if let SkipReason::UnknownModel { model } = reason {
                let model = (provider.clone(), model.clone());
                if self.removed.contains(&model) {
                    return Some("the user's models.json removes a model that a role names");
                }
                unknown = true;
            }
        }
        (self.saved && unknown)
            .then_some("`verona models refresh` may add a model that the catalog lacks")
    }

    /// Whether the user's override file removes `model` from any provider, so
    /// that a refresh cannot bring it back there.
    pub(crate) fn removed(&self, model: &ModelId) -> bool {
        self.removed.iter().any(|(_, removed)| removed == model)
    }
}
