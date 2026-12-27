//! Bound contracts for native tools, commands and renderers (#1581, #1584).
//!
//! Keep the document for inspection. Only its checked, reference-free
//! expansion reaches the validator. A native binding never exposes repair.

mod diagnostics;
mod json;
mod profile;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;
use verona_types::resource::ResourceLabel;
use verona_types::{Blake3Digest, ByteSize};

use super::{CompiledSchema, SchemaCache};

pub use diagnostics::{NativeSchemaError, SchemaIssue};
pub use json::{NativeJsonError, decode_native_json};

const PROFILE: u8 = 1;
const SOURCE_BYTES: ByteSize = ByteSize::from_kib(256);
const INSTANCE_BYTES: usize = 1024 * 1024;

/// Which value the caller will check against a native schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaBoundary {
    /// A tool mode's arguments.
    Arguments,
    /// A command's parameters.
    Parameters,
    /// A complete rendering context.
    Context,
    /// A tool mode's successful result.
    Success,
    /// A scope's structured outcome.
    Outcome,
}

impl fmt::Display for SchemaBoundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Arguments => "tool arguments",
            Self::Parameters => "command parameters",
            Self::Context => "rendering context",
            Self::Success => "tool success",
            Self::Outcome => "scope outcome",
        })
    }
}

struct Contract {
    canonical: Value,
    compiled: CompiledSchema,
    semantic_metadata: bool,
}

#[derive(Hash, PartialEq, Eq)]
struct CacheKey {
    profile: u8,
    revision: Blake3Digest,
    content: Blake3Digest,
}

#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<CacheKey, Arc<Contract>>>);

impl Cache {
    pub(super) fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

impl fmt::Debug for Cache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cache")
            .field("contracts", &self.len())
            .finish()
    }
}

#[derive(Clone, Debug)]
struct Binding {
    label: Arc<ResourceLabel>,
    revision: Blake3Digest,
    boundary: SchemaBoundary,
}

/// A strict native contract bound to a frozen declaration. Clone the binding
/// with a request so a later registration cannot change outstanding calls.
#[derive(Clone)]
pub struct NativeSchema {
    binding: Binding,
    contract: Arc<Contract>,
}

impl fmt::Debug for NativeSchema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeSchema")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

impl SchemaCache {
    /// Bind an offline native Draft 2020-12 document from the named resource
    /// at `revision`, which must include its frozen dependencies. Registration
    /// checks the root for each consumer even on a cache hit.
    ///
    /// # Errors
    ///
    /// Returns [`NativeSchemaError`] for invalid JSON, unsupported features,
    /// invalid references or annotations, or an incompatible boundary.
    pub fn native(
        &self,
        label: &ResourceLabel,
        revision: Blake3Digest,
        boundary: SchemaBoundary,
        source: &[u8],
    ) -> Result<NativeSchema, NativeSchemaError> {
        self.bind(label, revision, boundary, source, None)
    }

    /// Bind a host rendering context with one previously checked input.
    /// The host supplies a closed record with a null placeholder at
    /// `properties[field]`. Each source has its ordinary byte limit. The
    /// assembled record must fit the native expansion and nesting limits.
    ///
    /// # Errors
    ///
    /// Refuses malformed host documents, missing or occupied placeholders
    /// and any assembled context that fails the native profile.
    pub fn embedded_context(
        &self,
        label: &ResourceLabel,
        revision: Blake3Digest,
        source: &[u8],
        field: &str,
        input: &NativeSchema,
    ) -> Result<NativeSchema, NativeSchemaError> {
        self.bind(
            label,
            revision,
            SchemaBoundary::Context,
            source,
            Some((field, input.inlined().clone())),
        )
    }

    /// Bind a presentation context for a prefix of one array property in
    /// an already checked result. Keep the full result schema for evidence.
    /// Only the host may shorten the array, preserving each selected item.
    ///
    /// # Errors
    ///
    /// Refuses the same malformed contexts as [`Self::embedded_context`].
    pub fn embedded_prefix_context(
        &self,
        label: &ResourceLabel,
        revision: Blake3Digest,
        source: &[u8],
        field: &str,
        input: &NativeSchema,
        array: &str,
    ) -> Result<NativeSchema, NativeSchemaError> {
        let mut projected = input.inlined().clone();
        // The original may constrain the length or exact contents of the
        // entire array or enclosing record. A prefix preserves every other
        // profile-v1 check, including maxItems and all item constraints.
        if let Some(record) = projected.as_object_mut()
            && let Some(items) = record
                .get_mut("properties")
                .and_then(|fields| fields.get_mut(array))
                .and_then(Value::as_object_mut)
            && items.contains_key("items")
        {
            items.remove("minItems");
            items.remove("const");
            items.remove("enum");
            record.remove("const");
            record.remove("enum");
        }
        self.bind(
            label,
            revision,
            SchemaBoundary::Context,
            source,
            Some((field, projected)),
        )
    }

    fn bind(
        &self,
        label: &ResourceLabel,
        revision: Blake3Digest,
        boundary: SchemaBoundary,
        source: &[u8],
        embedded: Option<(&str, Value)>,
    ) -> Result<NativeSchema, NativeSchemaError> {
        let binding = Binding {
            label: Arc::new(label.clone()),
            revision,
            boundary,
        };
        let mut canonical = decode_native_json(source, SOURCE_BYTES).map_err(|error| {
            let issue = match error {
                NativeJsonError::TooLarge => SchemaIssue::limit(),
                NativeJsonError::Invalid => SchemaIssue::at(
                    "",
                    "invalid_json",
                    "one JSON document with unique keys",
                    "Check syntax, nesting and duplicate keys.",
                ),
            };
            binding.failure(issue)
        })?;
        canonical.sort_all_objects();
        // The epoch keeps this form for later binding. Some numbers grow
        // during normalization, so a valid source must fit in both forms.
        let mut bytes = canonical.to_string();
        if ByteSize::from_len(bytes.len()) > SOURCE_BYTES {
            return Err(binding.failure(SchemaIssue::limit()));
        }
        if let Some((field, input)) = embedded {
            let slot = canonical
                .get_mut("properties")
                .and_then(|fields| fields.get_mut(field))
                .filter(|slot| slot.is_null())
                .ok_or_else(|| {
                    binding.failure(SchemaIssue::at(
                        "/properties",
                        "context_field",
                        "a reserved context field",
                        "Provide a null placeholder for the bound input.",
                    ))
                })?;
            // The input was budgeted before inlining. Measure the complete
            // record before serialization and key the cache by its contents.
            *slot = input;
            if !json::fits(&canonical, profile::MAX_EXPANDED_BYTES) {
                return Err(binding.failure(SchemaIssue::limit()));
            }
            bytes = canonical.to_string();
        }
        let key = CacheKey {
            profile: PROFILE,
            revision,
            content: Blake3Digest::of(bytes.as_bytes()),
        };
        let mut cache = self.native.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Compile at most once, including when several bindings arrive
        // together. The compiler is bounded and performs no I/O.
        let contract = if let Some(found) = cache.get(&key) {
            Arc::clone(found)
        } else {
            Arc::new(profile::compile(canonical).map_err(|issue| binding.failure(issue))?)
        };
        if matches!(
            boundary,
            SchemaBoundary::Arguments | SchemaBoundary::Parameters | SchemaBoundary::Context
        ) && !profile::object_required(contract.compiled.schema())
        {
            return Err(binding.failure(SchemaIssue::at(
                "",
                "object_required",
                "a non-nullable object",
                "Use a closed record for this boundary.",
            )));
        }
        cache.entry(key).or_insert_with(|| Arc::clone(&contract));
        Ok(NativeSchema { binding, contract })
    }
}

impl NativeSchema {
    /// The checked document, retaining definitions and annotations.
    #[must_use]
    pub fn canonical(&self) -> &Value {
        &self.contract.canonical
    }

    /// The reachable contract with local references expanded, ready for
    /// embedding in a context or projecting to a provider.
    #[must_use]
    pub fn inlined(&self) -> &Value {
        self.contract.compiled.schema()
    }

    /// Identity of the schema export or the owner of a local definition.
    #[must_use]
    pub fn label(&self) -> &ResourceLabel {
        &self.binding.label
    }

    /// Frozen dependency identity supplied at registration.
    #[must_use]
    pub const fn revision(&self) -> Blake3Digest {
        self.binding.revision
    }

    /// Where this contract applies.
    #[must_use]
    pub const fn boundary(&self) -> SchemaBoundary {
        self.binding.boundary
    }

    /// Report optional `x-verona` metadata whose semantic checks are
    /// unavailable in profile v1. Required semantic checks fail registration.
    #[must_use]
    pub fn semantics_unavailable(&self) -> bool {
        self.contract.semantic_metadata
    }

    /// Check a value exactly as received. No repair or default insertion.
    ///
    /// # Errors
    ///
    /// Returns bounded [`NativeSchemaError`] diagnostics on a mismatch or a
    /// size or depth violation. No input values appear in those diagnostics.
    pub fn validate(&self, value: &Value) -> Result<(), NativeSchemaError> {
        if !json::fits(value, INSTANCE_BYTES) {
            return Err(self.binding.failure(SchemaIssue::limit()));
        }
        let mut errors = self.contract.compiled.validator.iter_errors(value);
        let Some(first) = errors.next() else {
            return Ok(());
        };
        let mut failure = self
            .binding
            .failure(SchemaIssue::mismatch(self.canonical(), &first));
        for error in errors {
            if failure.issues.len() == 8 {
                failure.omitted = true;
                break;
            }
            failure
                .issues
                .push(SchemaIssue::mismatch(self.canonical(), &error));
        }
        Err(failure)
    }
}
