//! Native diagnostics contain contract locations and expectations only (#1581).

use std::fmt;
use std::sync::Arc;

use jsonschema::ValidationError;
use jsonschema::error::ValidationErrorKind;
use serde_json::Value;
use verona_types::Blake3Digest;
use verona_types::resource::ResourceLabel;

use super::{Binding, SchemaBoundary};
use crate::schema::child_pointer;
use crate::validate::expected_type;

/// A failed registration or strict validation. No schema literals, rejected
/// values, parser errors or unexpected field names are retained.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct NativeSchemaError {
    /// The logical resource owning the contract.
    pub label: Arc<ResourceLabel>,
    /// The bound revision supplied by the host.
    pub revision: Blake3Digest,
    /// Where the contract applies.
    pub boundary: SchemaBoundary,
    /// The first eight problems, in validator order.
    pub issues: Vec<SchemaIssue>,
    /// More problems were omitted.
    pub omitted: bool,
}

impl fmt::Display for NativeSchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} schema {:.160} at {}",
            self.boundary,
            self.label.to_string(),
            self.revision
        )?;
        for issue in &self.issues {
            write!(
                f,
                "\n{} at #{} (schema #{}) expected {}. {}",
                issue.code,
                issue.instance_pointer,
                issue.schema_pointer,
                issue.expectation,
                issue.hint
            )?;
        }
        if self.omitted {
            f.write_str("\nMore problems omitted.")?;
        }
        Ok(())
    }
}

impl Binding {
    pub(super) fn failure(&self, issue: SchemaIssue) -> NativeSchemaError {
        NativeSchemaError {
            label: Arc::clone(&self.label),
            revision: self.revision,
            boundary: self.boundary,
            issues: vec![issue],
            omitted: false,
        }
    }
}

/// Safe details for one native contract problem. The empty pointer denotes
/// the root. A star masks an unsafe name or a path beyond the display limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaIssue {
    /// Stable reason, independent of validator wording.
    pub code: &'static str,
    /// Bounded JSON Pointer to the instance location, if known.
    pub instance_pointer: String,
    /// Bounded JSON Pointer into the canonical document, if known.
    pub schema_pointer: String,
    /// Structural expectation without literal values.
    pub expectation: String,
    /// A suggestion to the caller. Verona makes no change to the value.
    pub hint: &'static str,
}

impl SchemaIssue {
    pub(super) fn at(
        pointer: &str,
        code: &'static str,
        expected: &str,
        hint: &'static str,
    ) -> Self {
        Self {
            code,
            instance_pointer: String::new(),
            schema_pointer: safe_pointer(pointer),
            expectation: expected.to_owned(),
            hint,
        }
    }

    pub(super) fn limit() -> Self {
        Self::at(
            "",
            "limit",
            "a bounded document",
            "Reduce size, nesting or reference expansion.",
        )
    }

    pub(super) fn mismatch(canonical: &Value, error: &ValidationError<'_>) -> Self {
        // Legacy ArgumentIssue deliberately previews received values. This
        // boundary must not keep the validator's message or its source.
        let pointer = canonical_pointer(canonical, error.schema_path().as_str());
        let location = error.instance_path().as_str();
        let mut instance = safe_pointer(location);
        let mut issue = match error.kind() {
            ValidationErrorKind::Type { kind } => Self::at(
                &pointer,
                "type",
                &expected_type(kind),
                "Supply the declared JSON type.",
            ),
            ValidationErrorKind::Required { property } => {
                if let Some(name) = property.as_str() {
                    instance = safe_pointer(&child_pointer(location, name));
                }
                Self::at(
                    &pointer,
                    "required",
                    "a required field",
                    "Supply the missing field.",
                )
            }
            ValidationErrorKind::AdditionalProperties { .. } => Self::at(
                &pointer,
                "extra",
                "declared fields only",
                "Remove undeclared fields.",
            ),
            ValidationErrorKind::Constant { .. } | ValidationErrorKind::Enum { .. } => Self::at(
                &pointer,
                "choice",
                "a declared value",
                "Choose an allowed value.",
            ),
            ValidationErrorKind::Minimum { .. }
            | ValidationErrorKind::ExclusiveMinimum { .. }
            | ValidationErrorKind::Maximum { .. }
            | ValidationErrorKind::ExclusiveMaximum { .. } => Self::at(
                &pointer,
                "range",
                "a number within the declared range",
                "Check the numeric bounds.",
            ),
            ValidationErrorKind::MinItems { .. } | ValidationErrorKind::MaxItems { .. } => {
                Self::at(
                    &pointer,
                    "items",
                    "an array of the declared size",
                    "Check the item count.",
                )
            }
            ValidationErrorKind::MinLength { .. } | ValidationErrorKind::MaxLength { .. } => {
                Self::at(
                    &pointer,
                    "length",
                    "a string of the declared length",
                    "Check the character count.",
                )
            }
            _ => Self::at(
                &pointer,
                "constraint",
                "a value satisfying the contract",
                "Check the indicated constraint.",
            ),
        };
        issue.instance_pointer = instance;
        issue
    }
}

// Validator locations point into the inlined document. Follow references at
// the same positions to report the author's original definition.
fn canonical_pointer(canonical: &Value, expanded: &str) -> String {
    let mut pointer = String::new();
    for token in expanded.split('/').skip(1) {
        while let Some(target) = canonical
            .pointer(&pointer)
            .and_then(|node| node.get("$ref"))
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix('#'))
        {
            pointer = target.to_owned();
        }
        pointer.push('/');
        pointer.push_str(token);
    }
    pointer
}

fn safe_pointer(pointer: &str) -> String {
    let mut safe = String::new();
    for segment in pointer.split('/').skip(1) {
        let token = if segment.len() <= 64
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'$'))
        {
            segment
        } else {
            "*"
        };
        if safe.len() + token.len() + 1 > 190 {
            safe.push_str("/*");
            break;
        }
        safe.push('/');
        safe.push_str(token);
    }
    safe
}
