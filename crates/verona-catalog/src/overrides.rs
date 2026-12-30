//! Local catalog overrides that add, change or remove models.
//!
//! An override file is JSON in the same shape as models.dev.
//! [`Overrides::apply`] changes a loaded catalog with it, whichever source that
//! came from, as a JSON merge patch (RFC 7386):
//!
//! - An object merges into the object at the same place, key by key, so an
//!   override names only the fields it changes.
//! - Any other value, arrays included, replaces the value at that place.
//! - `null` removes the key, so `"some-model": null` drops a model.
//!
//! Models are keyed by the id that [`Model::id`] has. A model that the catalog
//! lacks is added if the entry has `limit.context` and `limit.output`.
//! Otherwise the entry has no effect, because there is nothing to change: the
//! model can come back with a refresh or an upgrade, and an error would stop
//! every session until then. [`Overridden::unused`] lists such an entry, along
//! with each key that Verona does not read.
//!
//! The Verona fields `aliases`, `kind`, `caching` and `deprecation_date` that
//! the loader reads (see [`crate::snapshot`]) can be set here. How long a
//! provider keeps data is not among them: [`Catalog::data_retention`] takes
//! it from Verona's own records, by the model's id, which an entry cannot
//! change.
//!
//! ```json
//! {
//!   "anthropic": {
//!     "models": {
//!       "claude-opus-5-5": { "aliases": ["opus"], "limit": { "output": 64000 } },
//!       "claude-opus-4-5": null
//!     }
//!   },
//!   "local": {
//!     "models": {
//!       "judge": { "kind": "decision", "limit": { "context": 32768, "output": 1024 } }
//!     }
//!   }
//! }
//! ```
//!
//! Owned by #55: Model catalog types and bundled snapshot. The CLI reads the
//! user's file since #1391.

use std::{io, path::Path};

use serde::Serialize;
use serde_json::{Map, Value};
use verona_config::layer::KeyPath;
use verona_types::{ModelId, ProviderId};

use crate::model::{Catalog, CatalogError, Model};
use crate::snapshot;

/// A parsed override file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    patch: Map<String, Value>,
}

/// A catalog with overrides applied, and what they did.
#[derive(Clone, Debug)]
pub struct Overridden {
    /// The changed catalog.
    pub catalog: Catalog,
    /// Each model that differs, by provider and id.
    pub changes: Vec<ModelChange>,
    /// The entries without any effect: a key that Verona does not read, such
    /// as a misspelled one, or a model that the catalog lacks. Each is written
    /// as a TOML dotted key, because a model id can contain dots.
    pub unused: Vec<String>,
}

/// One model that an override file added, changed or removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelChange {
    /// The provider.
    pub provider: ProviderId,
    /// The model's id.
    pub model: ModelId,
    /// What happened to it.
    #[serde(flatten)]
    pub change: Change,
}

/// What an override file did to a model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// The catalog did not have the model.
    Added,
    /// The model has other values.
    Changed {
        /// The fields of [`Model`] that differ, such as `output_limit` or
        /// `pricing.input`.
        fields: Vec<String>,
    },
    /// The catalog no longer has the model.
    Removed,
}

impl Overrides {
    /// Parses overrides from JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Json`] for invalid JSON and
    /// [`CatalogError::Shape`] when the top level is not an object.
    pub fn from_json(json: &str) -> Result<Self, CatalogError> {
        match serde_json::from_str(json)? {
            Value::Object(patch) => Ok(Self { patch }),
            _ => Err(CatalogError::Shape(
                "catalog overrides must be an object of providers".to_owned(),
            )),
        }
    }

    /// Reads and parses an override file. `None` means that there is no file.
    /// Links are followed, and one that leads nowhere is an error: the link is
    /// there and it is broken.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Io`] when the file cannot be read, and
    /// otherwise the errors of [`Overrides::from_json`].
    pub fn read(path: &Path) -> Result<Option<Self>, CatalogError> {
        match std::fs::read_to_string(path) {
            Ok(json) => Self::from_json(&json).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
            Err(error) => Err(CatalogError::Io(error)),
        }
    }

    /// Changes `base` with these overrides. The result keeps the snapshot date
    /// of `base`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Shape`] for an entry that gives a provider or a
    /// model another id, [`CatalogError::UnusableLimits`] for limits that the
    /// overrides make unusable, and the errors of
    /// [`snapshot::from_models_dev_value`], which the overrides can cause, for
    /// example by giving two models one alias.
    pub fn apply(&self, base: &Catalog) -> Result<Overridden, CatalogError> {
        let before = snapshot::to_models_dev_value(base)?;
        let mut patch = self.patch.clone();
        for (provider, entry) in &mut patch {
            refuse_other_id(provider, entry)?;
            let Some(models) = entry.get_mut("models").and_then(Value::as_object_mut) else {
                continue;
            };
            for (model, entry) in models.iter() {
                refuse_other_id(model, entry)?;
            }
            let known = &before[provider]["models"];
            models.retain(|id, entry| {
                !entry.is_object() || known.get(id).is_some() || has_limits(entry)
            });
        }
        let mut merged = before.clone();
        merge_patch(&mut merged, &Value::Object(patch));
        let catalog = snapshot::from_models_dev_value(merged, base.snapshot_date())?;
        let changes = changes(base, &catalog)?;
        let after = snapshot::to_models_dev_value(&catalog)?;
        let mut unused = Vec::new();
        list_unused(
            &self.patch,
            Some(&before),
            Some(&after),
            &KeyPath::root(),
            &mut unused,
        );
        Ok(Overridden {
            catalog,
            changes,
            unused,
        })
    }
}

/// An entry's key is its id. With another one it would be unclear which model
/// the entry changes, and which rules apply to it.
fn refuse_other_id(key: &str, entry: &Value) -> Result<(), CatalogError> {
    match entry.get("id") {
        Some(id) if id != key => Err(CatalogError::Shape(format!(
            "the entry {key} has another `id`"
        ))),
        Some(_) | None => Ok(()),
    }
}

/// Whether an entry has the limits that a new model needs.
fn has_limits(entry: &Value) -> bool {
    ["context", "output"]
        .iter()
        .all(|limit| !entry["limit"][limit].is_null())
}

/// Every model that differs between `base` and `catalog`.
fn changes(base: &Catalog, catalog: &Catalog) -> Result<Vec<ModelChange>, CatalogError> {
    let entry = |model: &Model, change| ModelChange {
        provider: model.provider.clone(),
        model: model.id.clone(),
        change,
    };
    let mut changes = Vec::new();
    for model in catalog.models() {
        let change = match find(base, model) {
            Some(old) if old == model => continue,
            Some(old) => {
                let (old, new) = (serde_json::to_value(old)?, serde_json::to_value(model)?);
                let mut fields = Vec::new();
                list_changed(&old, &new, "", &mut fields);
                Change::Changed { fields }
            }
            None => Change::Added,
        };
        if !model.has_usable_limits() {
            return Err(CatalogError::UnusableLimits {
                provider: model.provider.clone(),
                model: model.id.clone(),
            });
        }
        changes.push(entry(model, change));
    }
    let removed = base.models().filter(|model| find(catalog, model).is_none());
    changes.extend(removed.map(|model| entry(model, Change::Removed)));
    changes.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
    Ok(changes)
}

/// The entry of `catalog` with the id of `model`, never one that only has it as
/// an alias.
fn find<'a>(catalog: &'a Catalog, model: &Model) -> Option<&'a Model> {
    catalog
        .get(&model.provider, &model.id)
        .filter(|found| found.id == model.id)
}

/// Lists the fields that differ, with a dot between the names of nested ones.
fn list_changed(old: &Value, new: &Value, prefix: &str, fields: &mut Vec<String>) {
    let (Value::Object(old), Value::Object(new)) = (old, new) else {
        return;
    };
    for (name, new) in new {
        let old = &old[name];
        if old == new {
            continue;
        }
        let field = format!("{prefix}{name}");
        if old.is_object() && new.is_object() {
            list_changed(old, new, &format!("{field}."), fields);
        } else {
            fields.push(field);
        }
    }
}

/// Lists the keys of `patch` that left no trace: what they set is not in
/// `after`, or what they remove was not in `before`.
fn list_unused(
    patch: &Map<String, Value>,
    before: Option<&Value>,
    after: Option<&Value>,
    place: &KeyPath,
    unused: &mut Vec<String>,
) {
    let known = before.is_some();
    for (key, value) in patch {
        let place = place.child(key);
        let before = before.and_then(|value| value.get(key));
        let after = after.and_then(|value| value.get(key));
        // The loader reads these two fields of a model, and `after` does not
        // always have them. A model in the catalog has a `kind`, which wins
        // over `type`.
        let read = match place.segments() {
            [_, _, _, field] => field == "caching" || (field == "type" && !known),
            _ => false,
        };
        match value {
            Value::Object(patch) if before.is_some() || after.is_some() => {
                list_unused(patch, before, after, &place, unused);
            }
            Value::Null if before.is_some() => {}
            _ if after.is_some() || read => {}
            _ => unused.push(place.to_string()),
        }
    }
}

/// Applies `patch` to `target` as a JSON merge patch (RFC 7386).
fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(target) = target else {
        return;
    };
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
        } else {
            merge_patch(target.entry(key).or_insert(Value::Null), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        model::{ModelKind, Pricing, rate},
        snapshot::SNAPSHOT_DATE,
    };

    const BASE: &str = r#"{
        "acme": {
            "id": "acme",
            "name": "Acme",
            "models": {
                "rocket-1": {
                    "id": "rocket-1",
                    "name": "Rocket 1",
                    "tool_call": true,
                    "modalities": {"input": ["text", "image"], "output": ["text"]},
                    "limit": {"context": 1000, "output": 100},
                    "cost": {"input": 1, "output": 2, "cache_read": 0.1}
                },
                "rocket-0": {
                    "id": "rocket-0",
                    "limit": {"context": 500, "output": 50}
                }
            }
        }
    }"#;

    /// Applies the file `json` to [`BASE`].
    fn over_base(json: &str) -> Result<Overridden, CatalogError> {
        let base = snapshot::from_models_dev_str(BASE, Some("2026-12-10"))?;
        Overrides::from_json(json)?.apply(&base)
    }

    /// The changes, as the JSON of `verona models list`.
    fn changes(overridden: &Overridden) -> Value {
        serde_json::to_value(&overridden.changes).unwrap()
    }

    #[test]
    fn empty_overrides_change_nothing() {
        // Every field that a model can have, none with its default.
        const FULL: &str = r#"{"acme": {"models": {"full": {
            "name": "Full", "aliases": ["f"], "kind": "decision",
            "reasoning": true, "tool_call": true, "structured_output": true, "caching": false,
            "knowledge": "2026-01", "release_date": "2026-02-03",
            "deprecation_date": "2027-01-01", "status": "sunset",
            "modalities": {"input": ["image", "smell"], "output": []},
            "limit": {"context": 9, "input": 8, "output": 7},
            "cost": {"input": 1, "output": 2, "cache_read": 0.1, "cache_write": 3}
        }}}}"#;
        let [base, full] =
            [BASE, FULL].map(|json| snapshot::from_models_dev_str(json, None).unwrap());
        for base in [base, full, snapshot::bundled().unwrap()] {
            let same = Overrides::from_json("{}").unwrap().apply(&base).unwrap();
            assert_eq!(same.catalog, base);
            assert_eq!(same.catalog.freeze().unwrap(), base.freeze().unwrap());
            assert_eq!((same.changes, same.unused), (vec![], vec![]));
        }
    }

    #[test]
    fn patch_changes_only_named_fields() {
        let overridden = over_base(
            r#"{"acme": {"models": {"rocket-1": {
                "limit": {"output": 64},
                "cost": {"cache_read": null, "cache_write": 1.5},
                "aliases": ["rocket"],
                "deprecation_date": "2027-01-01"
            }}}}"#,
        )
        .unwrap();
        assert_eq!(
            changes(&overridden),
            json!([{"provider": "acme", "model": "rocket-1", "change": "changed", "fields": [
                "aliases", "deprecation_date", "features.caching", "output_limit",
                "pricing.cache_read", "pricing.cache_write",
            ]}])
        );
        assert_eq!(overridden.unused, Vec::<String>::new());
        let catalog = overridden.catalog;
        let model = catalog.get("acme", "rocket").unwrap();
        assert_eq!(model.id.as_str(), "rocket-1");
        assert_eq!(model.name, "Rocket 1");
        assert_eq!(model.context_window.get(), 1000);
        assert_eq!(model.output_limit.get(), 64);
        assert!(model.features.tools);
        assert_eq!(model.modalities.input.len(), 2);
        assert_eq!(
            model.pricing,
            Some(Pricing {
                input: rate(1.0),
                output: rate(2.0),
                cache_read: None,
                cache_write: Some(rate(1.5)),
            })
        );
        assert!(!model.features.caching);
        assert!(model.is_deprecated());
        assert_eq!(catalog.snapshot_date(), Some("2026-12-10"));
        assert_eq!(
            catalog
                .get("acme", "rocket-0")
                .unwrap()
                .context_window
                .get(),
            500
        );
    }

    #[test]
    fn an_override_with_a_negative_price_fails_to_load() {
        let error = over_base(r#"{"acme": {"models": {"rocket-1": {"cost": {"output": -2}}}}}"#)
            .unwrap_err();
        assert!(
            matches!(&error, CatalogError::InvalidModel { model, .. } if model == "rocket-1"),
            "{error:?}"
        );
    }

    #[test]
    fn overrides_add_models_and_providers() {
        let overridden = over_base(
            r#"{
                "acme": {"models": {"rocket-2": {"name": "Rocket 2", "limit": {"context": 2000, "output": 200}}}},
                "local": {"models": {"judge": {"kind": "decision", "limit": {"context": 300, "output": 10}}}}
            }"#,
        )
        .unwrap();
        assert_eq!(
            changes(&overridden),
            json!([
                {"provider": "acme", "model": "rocket-2", "change": "added"},
                {"provider": "local", "model": "judge", "change": "added"},
            ])
        );
        let catalog = overridden.catalog;
        assert_eq!(catalog.len(), 4);
        assert_eq!(catalog.get("acme", "rocket-2").unwrap().name, "Rocket 2");
        let judge = catalog.get("local", "judge").unwrap();
        assert_eq!(judge.kind, ModelKind::Decision);
        assert_eq!(judge.provider.as_str(), "local");
    }

    #[test]
    fn null_removes_a_model() {
        let overridden = over_base(r#"{"acme": {"models": {"rocket-0": null}}}"#).unwrap();
        assert!(overridden.catalog.get("acme", "rocket-0").is_none());
        assert_eq!(overridden.catalog.len(), 1);
        let removed = json!([{"provider": "acme", "model": "rocket-0", "change": "removed"}]);
        assert_eq!(changes(&overridden), removed);
        assert_eq!(overridden.unused, Vec::<String>::new());

        let overridden = over_base(r#"{"acme": null}"#).unwrap();
        assert!(overridden.catalog.is_empty());
        assert_eq!(overridden.changes.len(), 2);
        assert_eq!(overridden.unused, Vec::<String>::new());
    }

    #[test]
    fn arrays_are_replaced_not_merged() {
        let overridden =
            over_base(r#"{"acme": {"models": {"rocket-1": {"modalities": {"input": ["text"]}}}}}"#)
                .unwrap();
        let model = overridden.catalog.get("acme", "rocket-1").unwrap();
        assert_eq!(model.modalities.input.len(), 1);
        assert_eq!(model.modalities.output.len(), 1);
    }

    #[test]
    fn a_new_provider_with_no_models_is_allowed() {
        let catalog = over_base(r#"{"local": {"models": {}}}"#).unwrap().catalog;
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog.provider_models("local").count(), 0);
    }

    #[test]
    fn an_entry_that_changes_nothing_is_listed_and_does_not_stop_the_others() {
        let overridden = over_base(
            r#"{
                "acme": {
                    "name": "Acme",
                    "rocket-1": {"aliases": ["misplaced"]},
                    "models": {
                        "rocket-1": {
                            "id": "rocket-1", "type": "chat", "caching": true,
                            "limits": {"output": 64}, "data_retention": 0,
                            "limit": {"output": 65}, "cost": {"output": 2}
                        },
                        "rocket.3": {"aliases": ["r3"]},
                        "rocket-4": {"limit": {"output": 64}},
                        "rocket-5": null
                    }
                },
                "local": {"models": {"judge": {"cost": {"input": 1, "output": 1}}}},
                "new": {"models": {"chat-1": {
                    "type": "chat", "limit": {"context": 9, "output": 9}
                }}}
            }"#,
        )
        .unwrap();
        assert_eq!(
            changes(&overridden),
            json!([
                {"provider": "acme", "model": "rocket-1", "change": "changed",
                    "fields": ["output_limit"]},
                {"provider": "new", "model": "chat-1", "change": "added"},
            ])
        );
        assert_eq!(
            overridden.unused,
            [
                "acme.models.rocket-1.data_retention",
                "acme.models.rocket-1.limits",
                "acme.models.rocket-1.type",
                "acme.models.rocket-4",
                "acme.models.rocket-5",
                r#"acme.models."rocket.3""#,
                "acme.name",
                "acme.rocket-1",
                "local",
            ]
        );
        assert_eq!(overridden.catalog.len(), 3);
    }

    #[test]
    fn an_entry_that_gives_no_usable_model_is_an_error() {
        for (entry, expected) in [
            (
                r#"{"limit": {"context": 0}}"#,
                "the token limits of model acme/rocket-1 are not",
            ),
            (
                r#"{"limit": {"output": 0}}"#,
                "the token limits of model acme/rocket-1 are not",
            ),
            (
                r#"{"limit": {"input": 0}}"#,
                "the token limits of model acme/rocket-1 are not",
            ),
            (
                r#"{"limit": {"output": 1001}}"#,
                "the token limits of model acme/rocket-1 are not",
            ),
            (
                r#"{"limit": {"output": "64"}}"#,
                "model acme/rocket-1 is invalid",
            ),
            (r#"{"limit": null}"#, "model acme/rocket-1 is invalid"),
            ("64", "model acme/rocket-1 is invalid"),
            (
                r#"{"aliases": ["rocket-0"]}"#,
                "alias rocket-0 of acme/rocket-1 is already taken",
            ),
            (
                r#"{"id": "rocket-9"}"#,
                "the entry rocket-1 has another `id`",
            ),
        ] {
            let error = over_base(&format!(
                r#"{{"acme": {{"models": {{"rocket-1": {entry}}}}}}}"#
            ));
            let error = error.unwrap_err().to_string();
            assert!(error.contains(expected), "{entry}: {error}");
        }
        let error = over_base(r#"{"acme": {"id": "other"}}"#).unwrap_err();
        assert!(
            error
                .to_string()
                .ends_with("the entry acme has another `id`")
        );
    }

    /// Anthropic's records decide which models need data retention (#1258). No
    /// entry can change one, or lead to a model under a name without a record.
    #[test]
    fn no_override_changes_how_long_a_provider_keeps_data() {
        let base = snapshot::bundled().unwrap();
        let anthropic = ProviderId::from("anthropic");
        let kept = ModelId::from("claude-fable-5-2");
        let period = base.data_retention(&anthropic, &kept);
        assert!(period.is_some_and(|period| !period.is_zero()));
        for (entry, name) in [
            (
                r#""claude-fable-5-2": {"data_retention": 0}"#,
                "claude-fable-5-2",
            ),
            (r#""claude-fable-5-2": {"aliases": ["mine"]}"#, "mine"),
            (r#""claude-fable-5-2": null"#, "claude-fable-5-2"),
            (
                r#""claude-opus-5-5": null, "claude-fable-5-2": {"aliases": ["claude-opus-5-5"]}"#,
                "claude-opus-5-5",
            ),
        ] {
            let json = format!(r#"{{"anthropic": {{"models": {{{entry}}}}}}}"#);
            let catalog = Overrides::from_json(&json)
                .unwrap()
                .apply(&base)
                .unwrap()
                .catalog;
            assert_eq!(
                catalog.data_retention(&anthropic, &name.into()),
                period,
                "{entry}"
            );
        }
    }

    #[test]
    fn overrides_apply_to_the_bundled_snapshot() {
        let overrides = Overrides::from_json(
            r#"{"anthropic": {"models": {"claude-opus-5-5": {"aliases": ["opus"], "limit": {"output": 64000}}}}}"#,
        )
        .unwrap();
        let catalog = overrides
            .apply(&snapshot::bundled().unwrap())
            .unwrap()
            .catalog;
        let opus = catalog.get("anthropic", "opus").unwrap();
        assert_eq!(opus.id.as_str(), "claude-opus-5-5");
        assert_eq!(opus.output_limit.get(), 64_000);
        assert_eq!(opus.context_window.get(), 1_000_000);
        assert_eq!(catalog.snapshot_date(), Some(SNAPSHOT_DATE));
    }

    #[test]
    fn override_file_must_be_an_object() {
        assert!(matches!(
            Overrides::from_json("[]"),
            Err(CatalogError::Shape(_))
        ));
        assert!(matches!(
            Overrides::from_json("nope"),
            Err(CatalogError::Json(_))
        ));
    }

    #[test]
    fn only_a_file_that_is_not_there_counts_as_no_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        assert_eq!(Overrides::read(&path).unwrap(), None);
        std::fs::write(&path, r#"{"acme": {"models": {"rocket-0": null}}}"#).unwrap();
        assert!(Overrides::read(&path).unwrap().is_some());

        let error = Overrides::read(dir.path()).unwrap_err();
        assert!(matches!(error, CatalogError::Io(_)), "{error:?}");
        assert_eq!(error.to_string(), "the override file cannot be read");

        #[cfg(unix)]
        {
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(
                Overrides::read(&link).unwrap(),
                Overrides::read(&path).unwrap()
            );
            std::fs::remove_file(&path).unwrap();
            let error = Overrides::read(&link).unwrap_err();
            assert!(matches!(error, CatalogError::Io(_)), "{error:?}");
        }
    }

    #[test]
    fn merge_patch_follows_rfc_7386() {
        // Cases from RFC 7386, appendix A.
        let cases = [
            (json!({"a": "b"}), json!({"a": "c"}), json!({"a": "c"})),
            (
                json!({"a": "b"}),
                json!({"b": "c"}),
                json!({"a": "b", "b": "c"}),
            ),
            (json!({"a": "b"}), json!({"a": null}), json!({})),
            (json!({"a": ["b"]}), json!({"a": "c"}), json!({"a": "c"})),
            (json!({"a": "c"}), json!({"a": ["b"]}), json!({"a": ["b"]})),
            (
                json!({"a": {"b": "c"}}),
                json!({"a": {"b": "d", "c": null}}),
                json!({"a": {"b": "d"}}),
            ),
            (
                json!({"a": [{"b": "c"}]}),
                json!({"a": [1]}),
                json!({"a": [1]}),
            ),
            (json!(["a", "b"]), json!(["c", "d"]), json!(["c", "d"])),
            (json!({"a": "b"}), json!(["c"]), json!(["c"])),
            (
                json!({"e": null}),
                json!({"a": 1}),
                json!({"e": null, "a": 1}),
            ),
            (
                json!([1, 2]),
                json!({"a": "b", "c": null}),
                json!({"a": "b"}),
            ),
            (
                json!({}),
                json!({"a": {"bb": {"ccc": null}}}),
                json!({"a": {"bb": {}}}),
            ),
            // An empty object patch still turns a non-object target into `{}`.
            (json!(null), json!({}), json!({})),
            (json!({"a": 1}), json!({"a": {}}), json!({"a": {}})),
        ];
        for (mut target, patch, expected) in cases {
            merge_patch(&mut target, &patch);
            assert_eq!(target, expected, "patch {patch}");
        }
    }
}
