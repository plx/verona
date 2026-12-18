//! Local catalog overrides that add, patch or remove models.
//!
//! An override file is JSON in the same shape as models.dev, and it is applied
//! to the snapshot as a JSON merge patch (RFC 7386) before the catalog is
//! loaded:
//!
//! - An object merges into the object at the same place, key by key, so an
//!   override names only the fields it changes.
//! - Any other value, arrays included, replaces the value at that place.
//! - `null` removes the key, so `"some-model": null` drops a model.
//!
//! A model the snapshot lacks is added, and then needs at least its `limit`.
//! The Verona fields `aliases`, `kind`, `caching` and `deprecation_date` that
//! the loader reads (see [`crate::snapshot`]) can be set here.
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
//! Owned by #55: Model catalog types and bundled snapshot.

use std::path::Path;

use serde_json::{Map, Value};

use crate::model::{Catalog, CatalogError};
use crate::snapshot::{self, SNAPSHOT_DATE, SNAPSHOT_JSON};

/// A parsed override file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    patch: Map<String, Value>,
}

impl Overrides {
    /// No overrides.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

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

    /// Reads and parses an override file.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Io`] when the file cannot be read, and
    /// otherwise the errors of [`Overrides::from_json`].
    pub fn from_path(path: &Path) -> Result<Self, CatalogError> {
        let json = std::fs::read_to_string(path).map_err(|source| CatalogError::Io {
            path: path.to_owned(),
            source,
        })?;
        Self::from_json(&json)
    }

    /// Whether there is nothing to override.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patch.is_empty()
    }

    /// Applies the overrides to a catalog in the models.dev shape.
    pub fn apply_to(&self, base: &mut Value) {
        for (key, value) in &self.patch {
            merge_into(base, key, value);
        }
    }
}

/// Applies `patch` to `target` as a JSON merge patch (RFC 7386).
pub fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    for (key, value) in patch {
        merge_into(target, key, value);
    }
}

fn merge_into(target: &mut Value, key: &str, value: &Value) {
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(target) = target else {
        return;
    };
    if value.is_null() {
        target.remove(key);
    } else {
        merge_patch(target.entry(key).or_insert(Value::Null), value);
    }
}

/// Loads a catalog from models.dev JSON with `overrides` applied.
///
/// # Errors
///
/// Returns the errors of [`snapshot::from_models_dev_value`], which the
/// overrides can cause, for example by adding a model without limits.
pub fn load_with_overrides(
    base_json: &str,
    snapshot_date: Option<&str>,
    overrides: &Overrides,
) -> Result<Catalog, CatalogError> {
    let mut base: Value = serde_json::from_str(base_json)?;
    overrides.apply_to(&mut base);
    snapshot::from_models_dev_value(base, snapshot_date)
}

/// Loads the bundled snapshot with `overrides` applied. The catalog keeps
/// the snapshot's date.
///
/// # Errors
///
/// Returns the errors of [`load_with_overrides`].
pub fn bundled_with_overrides(overrides: &Overrides) -> Result<Catalog, CatalogError> {
    load_with_overrides(SNAPSHOT_JSON, Some(SNAPSHOT_DATE), overrides)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::model::{ModelKind, Pricing, rate};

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

    #[test]
    fn empty_overrides_change_nothing() {
        let with = load_with_overrides(BASE, None, &Overrides::empty()).unwrap();
        let without = snapshot::from_models_dev_str(BASE, None).unwrap();
        assert_eq!(with, without);
        assert!(Overrides::empty().is_empty());
    }

    #[test]
    fn patch_changes_only_named_fields() {
        let overrides = Overrides::from_json(
            r#"{"acme": {"models": {"rocket-1": {
                "limit": {"output": 64},
                "cost": {"cache_read": null, "cache_write": 1.5},
                "aliases": ["rocket"],
                "deprecation_date": "2027-01-01"
            }}}}"#,
        )
        .unwrap();
        let catalog = load_with_overrides(BASE, Some("2026-12-10"), &overrides).unwrap();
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
        let overrides =
            Overrides::from_json(r#"{"acme": {"models": {"rocket-1": {"cost": {"output": -2}}}}}"#)
                .unwrap();
        let error = load_with_overrides(BASE, None, &overrides).unwrap_err();
        assert!(
            matches!(&error, CatalogError::InvalidModel { model, .. } if model == "rocket-1"),
            "{error:?}"
        );
    }

    #[test]
    fn overrides_add_models_and_providers() {
        let overrides = Overrides::from_json(
            r#"{
                "acme": {"models": {"rocket-2": {"name": "Rocket 2", "limit": {"context": 2000, "output": 200}}}},
                "local": {"models": {"judge": {"kind": "decision", "limit": {"context": 300, "output": 10}}}}
            }"#,
        )
        .unwrap();
        let catalog = load_with_overrides(BASE, None, &overrides).unwrap();
        assert_eq!(catalog.len(), 4);
        assert_eq!(catalog.get("acme", "rocket-2").unwrap().name, "Rocket 2");
        let judge = catalog.get("local", "judge").unwrap();
        assert_eq!(judge.kind, ModelKind::Decision);
        assert_eq!(judge.provider.as_str(), "local");
    }

    #[test]
    fn null_removes_a_model() {
        let overrides =
            Overrides::from_json(r#"{"acme": {"models": {"rocket-0": null}}}"#).unwrap();
        let catalog = load_with_overrides(BASE, None, &overrides).unwrap();
        assert!(catalog.get("acme", "rocket-0").is_none());
        assert_eq!(catalog.len(), 1);
    }

    #[test]
    fn arrays_are_replaced_not_merged() {
        let overrides = Overrides::from_json(
            r#"{"acme": {"models": {"rocket-1": {"modalities": {"input": ["text"]}}}}}"#,
        )
        .unwrap();
        let catalog = load_with_overrides(BASE, None, &overrides).unwrap();
        let model = catalog.get("acme", "rocket-1").unwrap();
        assert_eq!(model.modalities.input.len(), 1);
        assert_eq!(model.modalities.output.len(), 1);
    }

    #[test]
    fn a_new_provider_with_no_models_is_allowed() {
        let overrides = Overrides::from_json(r#"{"local": {"models": {}}}"#).unwrap();
        let catalog = load_with_overrides(BASE, None, &overrides).unwrap();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog.provider_models("local").count(), 0);
    }

    #[test]
    fn a_new_model_without_limits_is_an_error() {
        let overrides =
            Overrides::from_json(r#"{"acme": {"models": {"rocket-3": {"name": "R3"}}}}"#).unwrap();
        let err = load_with_overrides(BASE, None, &overrides).unwrap_err();
        assert!(matches!(err, CatalogError::InvalidModel { ref model, .. } if model == "rocket-3"));
    }

    #[test]
    fn overrides_apply_to_the_bundled_snapshot() {
        let overrides = Overrides::from_json(
            r#"{"anthropic": {"models": {"claude-opus-5-5": {"aliases": ["opus"], "limit": {"output": 64000}}}}}"#,
        )
        .unwrap();
        let catalog = bundled_with_overrides(&overrides).unwrap();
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
    fn override_file_is_read_from_disk() {
        let dir = std::env::temp_dir().join(format!("verona-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("overrides.json");
        std::fs::write(&path, r#"{"acme": {"models": {"rocket-0": null}}}"#).unwrap();
        let overrides = Overrides::from_path(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!overrides.is_empty());

        let err = Overrides::from_path(&dir.join("missing.json")).unwrap_err();
        assert!(matches!(err, CatalogError::Io { .. }));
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
