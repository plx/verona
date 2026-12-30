//! Owned by #62: JSON Schema derivation, validation, and repair for tool arguments.
//!
//! This module produces the input schemas tools advertise, and rewrites a
//! schema for a reader that understands less of JSON Schema:
//!
//! - [`input_schema_for`] derives a schema from a Rust argument type with
//!   schemars, configured so that providers accept it: no `$schema` or root
//!   `title`, subschemas inlined where the type is not recursive, and only the
//!   `format` values JSON Schema defines.
//! - [`SchemaSubset`] strips a listed set of keywords from a schema and can
//!   inline `$ref`s first. The script stub renderer uses it for declarations.
//!   The host uses [`SchemaSubset::project_native`] to freeze a provider's
//!   view of a native input contract before sending a request (#1582).
//!
//! Validation and repair of the arguments a model sends live in
//! [`crate::validate`].

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use schemars::transform::RestrictFormats;
use serde_json::{Map, Value};

use crate::validate::{NativeSchema, SchemaBoundary};

/// The `format` values JSON Schema 2020-12 defines.
///
/// schemars also emits formats of its own, such as `uint32` or `double`, that
/// strict providers reject. [`input_schema_for`] keeps only these.
pub const STANDARD_FORMATS: &[&str] = &[
    "date-time",
    "date",
    "time",
    "duration",
    "email",
    "idn-email",
    "hostname",
    "idn-hostname",
    "ipv4",
    "ipv6",
    "uri",
    "uri-reference",
    "iri",
    "iri-reference",
    "uuid",
    "uri-template",
    "json-pointer",
    "relative-json-pointer",
    "regex",
];

/// Keywords whose value is a map from names to subschemas.
///
/// Draft-07 `dependencies` maps names to either a subschema or a list of
/// property names; the list form is skipped because it is not an object.
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

/// Keywords whose value is a single subschema.
const SCHEMA_KEYWORDS: &[&str] = &[
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
    "items",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];

/// Keywords whose value is a list of subschemas.
const SCHEMA_LIST_KEYWORDS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems", "items"];

/// A tool schema that could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchemaError {
    /// The schema is not a valid JSON Schema, or uses a draft or feature the
    /// validator does not support.
    #[error("invalid tool schema: {0}")]
    Invalid(String),
    /// A `$ref` in the schema points somewhere that cannot be resolved without
    /// fetching it, or nowhere at all.
    #[error("unresolvable reference in tool schema: {0}")]
    Reference(String),
}

/// A provider cannot be offered this native input (#1582).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NativeProjectionError {
    /// Success schemas, command parameters and contexts stay on the host.
    #[error("a provider declaration needs a tool argument contract")]
    Boundary,
    /// Omitting an input, its type or its required status is ambiguous.
    #[error("the provider subset cannot express the native input structure")]
    Structure,
}

/// Derives the input schema for a tool whose arguments deserialize into `T`.
///
/// The result is a JSON Schema 2020-12 document shaped for providers:
///
/// - no `$schema` keyword and no root `title` (the Rust type name);
/// - subschemas inlined, so `$ref` and `$defs` appear only for recursive
///   types;
/// - `format` limited to [`STANDARD_FORMATS`];
/// - an object root always carries `properties`, even when it is empty.
///
/// Doc comments on the type and its fields become `description`s, which is
/// how parameter documentation reaches the model. Providers expect an object
/// at the root, so `T` should be a struct (or a map).
///
/// ```
/// use schemars::JsonSchema;
/// use serde::Deserialize;
/// use serde_json::json;
///
/// /// Arguments for a read tool.
/// #[derive(Deserialize, JsonSchema)]
/// struct ReadArgs {
///     /// File to read.
///     path: String,
///     /// First line to return.
///     offset: Option<u32>,
/// }
///
/// let schema = verona_tools::schema::input_schema_for::<ReadArgs>();
/// assert_eq!(schema["type"], "object");
/// assert_eq!(schema["required"], json!(["path"]));
/// assert_eq!(schema["properties"]["path"]["description"], "File to read.");
/// assert!(schema.get("$schema").is_none());
/// // schemars would say `"format": "uint32"`, which strict providers reject.
/// assert!(schema["properties"]["offset"].get("format").is_none());
/// ```
#[must_use]
pub fn input_schema_for<T: JsonSchema + ?Sized>() -> Value {
    let mut formats = RestrictFormats::default();
    formats.infer_from_meta_schema = false;
    formats.allowed_formats = STANDARD_FORMATS
        .iter()
        .map(|format| Cow::Borrowed(*format))
        .collect();
    let generator = SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.meta_schema = None;
            settings.inline_subschemas = true;
        })
        .with_transform(formats)
        .into_generator();
    let mut schema = generator.into_root_schema_for::<T>().to_value();
    if let Some(root) = schema.as_object_mut() {
        root.remove("title");
        if root.get("type").and_then(Value::as_str) == Some("object")
            && !root.contains_key("properties")
        {
            root.insert("properties".to_owned(), Value::Object(Map::new()));
        }
    }
    schema
}

/// The JSON Schema keywords one reader of a schema accepts, given as the list
/// of keywords it does not.
///
/// Applying a subset walks every subschema, including those under `$defs`,
/// `properties`, `items`, and the composition keywords `allOf`, `anyOf`, and
/// `oneOf`, and removes each listed keyword. Property names are never
/// mistaken for keywords, so a property called `format` stays.
///
/// Provider adapters send the prepared schemas unchanged. A host can select
/// a subset at registration with [`SchemaSubset::project_native`]. The
/// script stub renderer in `verona-script` applies
/// [`SchemaSubset::full`] with [`SchemaSubset::with_inlined_refs`] to inline
/// references before it writes type-checker declarations.
///
/// The filtered schema is for its reader only. Check arguments against the
/// original schema with [`crate::validate`], so that a stripped keyword is
/// still enforced.
///
/// ```
/// use serde_json::json;
/// use verona_tools::schema::SchemaSubset;
///
/// let subset = SchemaSubset::new("example", ["minimum", "pattern"]);
/// let filtered = subset
///     .apply(&json!({
///         "type": "object",
///         "properties": {
///             "count": {"type": "integer", "minimum": 1},
///             "pattern": {"type": "string", "pattern": "^a"}
///         }
///     }))
///     .unwrap();
/// assert_eq!(
///     filtered.schema,
///     json!({
///         "type": "object",
///         "properties": {
///             "count": {"type": "integer"},
///             "pattern": {"type": "string"}
///         }
///     })
/// );
/// assert_eq!(filtered.stripped.len(), 2);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaSubset {
    name: Cow<'static, str>,
    unsupported: BTreeSet<Cow<'static, str>>,
    inline_refs: bool,
}

impl SchemaSubset {
    /// A subset named `name` (usually its reader) that strips every keyword
    /// in `unsupported`.
    #[must_use]
    pub fn new<I, K>(name: impl Into<Cow<'static, str>>, unsupported: I) -> Self
    where
        I: IntoIterator<Item = K>,
        K: Into<Cow<'static, str>>,
    {
        Self {
            name: name.into(),
            unsupported: unsupported.into_iter().map(Into::into).collect(),
            inline_refs: false,
        }
    }

    /// A subset that accepts every keyword and changes nothing.
    #[must_use]
    pub fn full(name: impl Into<Cow<'static, str>>) -> Self {
        Self::new(name, std::iter::empty::<&'static str>())
    }

    /// Replaces every `$ref` with the schema it points to before stripping,
    /// for readers that do not resolve references.
    ///
    /// A recursive type cannot be inlined, so its `$ref`s stay in place.
    #[must_use]
    pub fn with_inlined_refs(mut self) -> Self {
        self.inline_refs = true;
        self
    }

    /// The name this subset was given.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this subset strips `keyword`.
    #[must_use]
    pub fn strips(&self, keyword: &str) -> bool {
        self.unsupported.contains(keyword)
    }

    /// The keywords this subset strips, in sorted order.
    pub fn unsupported(&self) -> impl Iterator<Item = &str> {
        self.unsupported.iter().map(AsRef::as_ref)
    }

    /// Returns `schema` with every unsupported keyword removed, and a record
    /// of what was removed.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError::Reference`] when this subset inlines references
    /// and one of them cannot be resolved locally.
    pub fn apply(&self, schema: &Value) -> Result<FilteredSchema, SchemaError> {
        let mut schema = if self.inline_refs {
            jsonschema::dereference(schema)
                .map_err(|error| SchemaError::Reference(error.to_string()))?
        } else {
            schema.clone()
        };
        let mut stripped = Vec::new();
        if !self.unsupported.is_empty() {
            let mut pointer = String::new();
            self.strip(&mut schema, &mut pointer, &mut stripped);
        }
        Ok(FilteredSchema { schema, stripped })
    }

    /// Project only the reachable input of a native tool (#1582). Native
    /// registration has already bounded and expanded references. Always
    /// withhold host metadata. Record every removed keyword, including
    /// constraints that the original contract will still enforce locally.
    ///
    /// # Errors
    ///
    /// Refuses a non-argument contract or a projection that loses a field,
    /// type, item schema or required input.
    pub fn project_native(
        &self,
        input: &NativeSchema,
    ) -> Result<FilteredSchema, NativeProjectionError> {
        if input.boundary() != SchemaBoundary::Arguments {
            return Err(NativeProjectionError::Boundary);
        }
        let mut reader = self.clone();
        reader.unsupported.insert(Cow::Borrowed("x-verona"));
        let mut schema = input.inlined().clone();
        let mut stripped = Vec::new();
        reader.strip(&mut schema, &mut String::new(), &mut stripped);
        if stripped.iter().any(|loss| {
            matches!(
                loss.keyword.as_str(),
                "properties" | "type" | "items" | "required"
            )
        }) {
            return Err(NativeProjectionError::Structure);
        }
        Ok(FilteredSchema { schema, stripped })
    }

    /// Strips unsupported keywords from the schema at `pointer` and every
    /// subschema below it.
    fn strip(&self, schema: &mut Value, pointer: &mut String, stripped: &mut Vec<StrippedKeyword>) {
        let Some(object) = schema.as_object_mut() else {
            // `true` and `false` schemas have no keywords.
            return;
        };
        let keywords: Vec<String> = object
            .keys()
            .filter(|keyword| self.strips(keyword))
            .cloned()
            .collect();
        for keyword in keywords {
            object.remove(&keyword);
            stripped.push(StrippedKeyword {
                location: child_pointer(pointer, &keyword),
                keyword,
            });
        }
        for (keyword, value) in object.iter_mut() {
            let len = pointer.len();
            push_token(pointer, keyword);
            match value {
                Value::Object(map) if SCHEMA_MAP_KEYWORDS.contains(&keyword.as_str()) => {
                    for (name, subschema) in map.iter_mut() {
                        let len = pointer.len();
                        push_token(pointer, name);
                        self.strip(subschema, pointer, stripped);
                        pointer.truncate(len);
                    }
                }
                Value::Array(list) if SCHEMA_LIST_KEYWORDS.contains(&keyword.as_str()) => {
                    for (index, subschema) in list.iter_mut().enumerate() {
                        let len = pointer.len();
                        push_token(pointer, &index.to_string());
                        self.strip(subschema, pointer, stripped);
                        pointer.truncate(len);
                    }
                }
                _ if SCHEMA_KEYWORDS.contains(&keyword.as_str()) => {
                    self.strip(value, pointer, stripped);
                }
                // Any other keyword holds data, such as `enum` or `default`.
                _ => {}
            }
            pointer.truncate(len);
        }
    }
}

/// A schema after [`SchemaSubset::apply`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FilteredSchema {
    /// The schema with references inlined, if the subset inlines them, and
    /// the unsupported keywords removed.
    pub schema: Value,
    /// Each keyword that was removed, in document order.
    pub stripped: Vec<StrippedKeyword>,
}

/// A keyword [`SchemaSubset::apply`] removed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StrippedKeyword {
    /// The JSON Pointer of the removed keyword within the schema, such as
    /// `/properties/count/minimum`.
    pub location: String,
    /// The keyword, such as `minimum`.
    pub keyword: String,
}

impl fmt::Display for StrippedKeyword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stripped `{}` at {}", self.keyword, self.location)
    }
}

/// Appends one escaped JSON Pointer reference token to `pointer`.
fn push_token(pointer: &mut String, token: &str) {
    pointer.push('/');
    for c in token.chars() {
        match c {
            '~' => pointer.push_str("~0"),
            '/' => pointer.push_str("~1"),
            c => pointer.push(c),
        }
    }
}

/// `pointer` extended by one token.
pub(crate) fn child_pointer(pointer: &str, token: &str) -> String {
    let mut child = pointer.to_owned();
    push_token(&mut child, token);
    child
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn a_native_projection_removes_keywords_only_at_schema_positions() {
        let cache = crate::validate::SchemaCache::new();
        let bind = |boundary| {
            cache
                .native(
                    &"@builtin//read:input".parse().unwrap(),
                    verona_types::Blake3Digest::of(b"v1"),
                    boundary,
                    br##"{
                    "type":"object", "additionalProperties":false,
                    "properties":{"minimum":{"$ref":"#/$defs/item"}},
                    "required":["minimum"],
                    "$defs":{
                        "item":{"type":"array","items":{"type":"integer","minimum":0},
                            "x-verona":{"type":"local"}},
                        "unused":{"type":"string"}
                    }
                }"##,
                )
                .unwrap()
        };
        let input = bind(SchemaBoundary::Arguments);
        let subset = SchemaSubset::new("narrow", ["minimum"]).with_inlined_refs();
        let filtered = subset.project_native(&input).unwrap();
        assert_eq!(
            filtered.schema,
            json!({
                "type":"object", "additionalProperties":false,
                "properties":{"minimum":{"type":"array","items":{"type":"integer"}}},
                "required":["minimum"]
            })
        );
        assert_eq!(
            filtered
                .stripped
                .iter()
                .map(|loss| loss.location.as_str())
                .collect::<Vec<_>>(),
            [
                "/properties/minimum/x-verona",
                "/properties/minimum/items/minimum"
            ]
        );
        assert!(input.validate(&json!({"minimum":[-1]})).is_err());
        for forbidden in ["type", "properties", "required", "items"] {
            assert_eq!(
                SchemaSubset::new("incomplete", [forbidden]).project_native(&input),
                Err(NativeProjectionError::Structure)
            );
        }
        assert_eq!(
            subset.project_native(&bind(SchemaBoundary::Success)),
            Err(NativeProjectionError::Boundary)
        );
    }

    /// Arguments with nested structs, options, and integer formats.
    #[derive(Deserialize, JsonSchema)]
    #[expect(dead_code, reason = "the tests read only the derived schema")]
    struct EditArgs {
        /// File to edit.
        path: String,
        /// Replacements to make.
        edits: Vec<Edit>,
        /// Lines of context.
        context: Option<u8>,
    }

    /// One replacement.
    #[derive(Deserialize, JsonSchema)]
    #[expect(dead_code, reason = "the tests read only the derived schema")]
    struct Edit {
        old_string: String,
        new_string: String,
    }

    /// A recursive type, which cannot be inlined.
    #[derive(Deserialize, JsonSchema)]
    #[expect(dead_code, reason = "the tests read only the derived schema")]
    struct Tree {
        name: String,
        children: Vec<Tree>,
    }

    // A tool with no arguments. No doc comment, so no description.
    #[derive(Deserialize, JsonSchema)]
    struct NoArgs {}

    #[test]
    fn derived_schema_is_shaped_for_providers() {
        let schema = input_schema_for::<EditArgs>();
        assert_eq!(
            schema,
            json!({
                "description": "Arguments with nested structs, options, and integer formats.",
                "type": "object",
                "properties": {
                    "path": {"description": "File to edit.", "type": "string"},
                    "edits": {
                        "description": "Replacements to make.",
                        "type": "array",
                        "items": {
                            "description": "One replacement.",
                            "type": "object",
                            "properties": {
                                "old_string": {"type": "string"},
                                "new_string": {"type": "string"}
                            },
                            "required": ["old_string", "new_string"]
                        }
                    },
                    "context": {
                        "description": "Lines of context.",
                        "type": ["integer", "null"],
                        "minimum": 0,
                        "maximum": 255
                    }
                },
                "required": ["path", "edits"]
            })
        );
    }

    #[test]
    fn argument_free_tools_get_empty_properties() {
        let schema = input_schema_for::<NoArgs>();
        assert_eq!(schema, json!({"type": "object", "properties": {}}));
    }

    #[test]
    fn recursive_types_keep_their_refs() {
        let schema = input_schema_for::<Tree>();
        assert_eq!(
            schema["properties"]["children"]["items"],
            json!({"$ref": "#"})
        );
    }

    #[test]
    fn subset_strips_listed_keywords_everywhere() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "format": {"type": "string", "format": "uri"},
                "n": {"anyOf": [{"type": "integer", "minimum": 0}, {"type": "null"}]},
                "list": {
                    "type": "array",
                    "items": {"$ref": "#/$defs/item"},
                    "uniqueItems": true
                }
            },
            "$defs": {
                "item": {"type": "string", "format": "date", "default": {"format": "kept"}}
            },
            "additionalProperties": false
        });
        let subset = SchemaSubset::new(
            "test",
            [
                "$schema",
                "format",
                "minimum",
                "uniqueItems",
                "additionalProperties",
            ],
        );
        let filtered = subset.apply(&schema).unwrap();
        assert_eq!(
            filtered.schema,
            json!({
                "type": "object",
                "properties": {
                    // The property named `format` survives; its keyword does not.
                    "format": {"type": "string"},
                    "n": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
                    "list": {"type": "array", "items": {"$ref": "#/$defs/item"}}
                },
                "$defs": {
                    // `default` holds data, so its contents are left alone.
                    "item": {"type": "string", "default": {"format": "kept"}}
                }
            })
        );
        let stripped: Vec<String> = filtered.stripped.iter().map(ToString::to_string).collect();
        assert_eq!(
            stripped,
            [
                "stripped `$schema` at /$schema",
                "stripped `additionalProperties` at /additionalProperties",
                "stripped `format` at /$defs/item/format",
                "stripped `format` at /properties/format/format",
                "stripped `uniqueItems` at /properties/list/uniqueItems",
                "stripped `minimum` at /properties/n/anyOf/0/minimum",
            ]
        );
    }

    #[test]
    fn subset_can_inline_refs_first() {
        let schema = json!({
            "type": "object",
            "properties": {"item": {"$ref": "#/$defs/item"}},
            "$defs": {"item": {"type": "string", "maxLength": 4}}
        });
        let subset = SchemaSubset::new("no-refs", ["$defs", "maxLength"]).with_inlined_refs();
        let filtered = subset.apply(&schema).unwrap();
        assert_eq!(
            filtered.schema,
            json!({"type": "object", "properties": {"item": {"type": "string"}}})
        );
    }

    #[test]
    fn subset_reports_unresolvable_refs_when_inlining() {
        let schema = json!({"properties": {"x": {"$ref": "#/$defs/missing"}}});
        let subset = SchemaSubset::full("strict").with_inlined_refs();
        assert!(matches!(
            subset.apply(&schema),
            Err(SchemaError::Reference(_))
        ));
    }

    #[test]
    fn full_subset_changes_nothing() {
        let schema = json!({"type": "object", "properties": {"a": {"minimum": 1}}});
        let filtered = SchemaSubset::full("all").apply(&schema).unwrap();
        assert_eq!(filtered.schema, schema);
        assert_eq!(filtered.stripped, Vec::<StrippedKeyword>::new());
    }

    #[test]
    fn subset_strips_inside_draft_07_dependencies() {
        let schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "dependencies": {
                "trigger": {"properties": {"count": {"type": "integer", "minimum": 1}}},
                "minimum": ["count"]
            }
        });
        let filtered = SchemaSubset::new("t", ["minimum"]).apply(&schema).unwrap();
        assert_eq!(
            filtered.schema,
            json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "dependencies": {
                    "trigger": {"properties": {"count": {"type": "integer"}}},
                    // A property dependency lists names; nothing in it is a keyword.
                    "minimum": ["count"]
                }
            })
        );
        assert_eq!(
            filtered.stripped[0].location,
            "/dependencies/trigger/properties/count/minimum"
        );
        assert_eq!(filtered.stripped.len(), 1);
    }

    #[test]
    fn pointer_tokens_are_escaped() {
        let schema = json!({"properties": {"a/b~c": {"minimum": 1}}});
        let filtered = SchemaSubset::new("t", ["minimum"]).apply(&schema).unwrap();
        assert_eq!(filtered.stripped[0].location, "/properties/a~1b~0c/minimum");
    }
}
