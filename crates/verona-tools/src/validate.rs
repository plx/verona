//! Owned by #62: JSON Schema derivation, validation, and repair for tool arguments.
//!
//! Tool arguments arrive from a model, so they are checked before a tool
//! runs:
//!
//! - [`CompiledSchema`] wraps a compiled validator for one input schema, and
//!   [`SchemaCache`] keeps one per distinct schema so each is compiled once.
//!   Schemas may use JSON Schema 2020-12 `$ref`, `$defs`, and composition, as
//!   MCP tools do; earlier drafts are detected from `$schema`.
//! - [`ArgumentErrors`] describes a failed check for the model: where in the
//!   arguments each problem is and what was expected there.
//! - [`CompiledSchema::validate_or_repair`] first tries a lenient repair pass
//!   for the mistakes models commonly make, and reports each fix it kept as a
//!   [`Repair`]. A repair is kept only when the repaired arguments then pass
//!   validation in full.
//! - [`SchemaCache::native`] opts new declarations into a closed, offline
//!   profile. [`NativeSchema`] checks strictly at every boundary (#1581).
//!
//! The `verona-core` scheduler is where model tool calls are checked. While
//! it resolves a response's calls, after fallback dispatch and before the
//! `BeforeTool` hooks and permission checks, it validates each local call
//! against the input schema its invocation presented, with one
//! [`SchemaCache`] per agent loop. It runs repaired calls with the repaired
//! arguments and gives the model [`Checked::note`] with the result. It
//! refuses calls that still fail, with the [`ArgumentErrors`] text. A hook's
//! rewrite is checked again with [`CompiledSchema::validate`], without
//! repair. Scope tools, script calls and structured output keep their own
//! checks, and a schema that does not compile leaves its calls unchecked.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Write as _};
use std::sync::{Arc, PoisonError, RwLock};

use jsonschema::error::{TypeKind, ValidationErrorKind};
use jsonschema::paths::{Location, LocationSegment};
use jsonschema::{JsonType, JsonTypeSet, ValidationError, Validator};
use serde_json::Value;

use crate::schema::SchemaError;

mod native;
pub use native::{
    NativeJsonError, NativeSchema, NativeSchemaError, SchemaBoundary, SchemaIssue,
    decode_native_json,
};

/// The most repair rounds one call makes. Each round can expose problems
/// inside a value the previous round parsed, so a few rounds are needed for
/// nested stringified objects.
const MAX_REPAIR_ROUNDS: usize = 8;

/// The longest preview of a received value shown in an error message.
const PREVIEW_CHARS: usize = 60;

/// The most alternatives listed when a value matches none of them.
const MAX_ALTERNATIVES: usize = 5;

/// An input schema compiled for validation.
#[derive(Debug)]
pub struct CompiledSchema {
    schema: Value,
    validator: Validator,
}

impl CompiledSchema {
    /// Compiles `schema`.
    ///
    /// The draft comes from `$schema` and defaults to 2020-12. References must
    /// resolve within the schema: nothing is fetched.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError::Invalid`] when `schema` is not a valid JSON
    /// Schema, and [`SchemaError::Reference`] when a `$ref` cannot be resolved
    /// within it.
    pub fn compile(schema: &Value) -> Result<Self, SchemaError> {
        let validator = jsonschema::validator_for(schema).map_err(|error| match error.kind() {
            ValidationErrorKind::Referencing(reference) => {
                SchemaError::Reference(reference.to_string())
            }
            _ => SchemaError::Invalid(error.to_string()),
        })?;
        Ok(Self {
            schema: schema.clone(),
            validator,
        })
    }

    /// The schema this was compiled from.
    #[must_use]
    pub fn schema(&self) -> &Value {
        &self.schema
    }

    /// Checks `arguments` against the schema, without repairing them.
    ///
    /// # Errors
    ///
    /// Returns every problem found, described for the model.
    pub fn validate(&self, arguments: &Value) -> Result<(), ArgumentErrors> {
        let issues: Vec<ArgumentIssue> = self
            .validator
            .iter_errors(arguments)
            .map(|error| ArgumentIssue::from_error(&error))
            .collect();
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ArgumentErrors { issues })
        }
    }

    /// Checks `arguments`, repairing common mistakes when they do not pass
    /// as sent.
    ///
    /// Valid arguments are returned unchanged with no repairs. Otherwise the
    /// repair pass fixes what it can:
    ///
    /// - a JSON object or array sent as a string is parsed
    ///   ([`RepairKind::ParsedJsonString`]), including the whole arguments
    ///   object;
    /// - a number sent as a string is converted ([`RepairKind::NumberFromString`]);
    /// - `true` or `false` sent as a string is converted
    ///   ([`RepairKind::BooleanFromString`]);
    /// - `null` for an optional property that does not accept it removes the
    ///   property ([`RepairKind::DroppedNull`]).
    ///
    /// Each fix applies only where the schema rejects the value as sent and
    /// accepts the fixed type, so a string field that happens to hold JSON is
    /// never touched.
    ///
    /// ```
    /// use serde_json::json;
    /// use verona_tools::validate::CompiledSchema;
    ///
    /// let schema = CompiledSchema::compile(&json!({
    ///     "type": "object",
    ///     "properties": {"limit": {"type": "integer"}},
    ///     "required": ["limit"]
    /// }))
    /// .unwrap();
    ///
    /// let checked = schema.validate_or_repair(json!({"limit": "10"})).unwrap();
    /// assert_eq!(checked.arguments, json!({"limit": 10}));
    /// assert_eq!(
    ///     checked.note().unwrap(),
    ///     "Verona repaired the tool arguments before running the tool:\n\
    ///      - arguments.limit: read the string \"10\" as the number 10"
    /// );
    /// ```
    ///
    /// # Errors
    ///
    /// When the arguments still fail after repair, returns the problems that
    /// remain, located in the repaired arguments.
    pub fn validate_or_repair(&self, arguments: Value) -> Result<Checked, ArgumentErrors> {
        if self.validator.is_valid(&arguments) {
            return Ok(Checked {
                arguments,
                repairs: Vec::new(),
            });
        }
        let (arguments, repairs) = self.repair(arguments);
        self.validate(&arguments)?;
        Ok(Checked { arguments, repairs })
    }

    /// Applies repairs until a round finds nothing more to fix.
    fn repair(&self, mut arguments: Value) -> (Value, Vec<Repair>) {
        let mut repairs = Vec::new();
        for _ in 0..MAX_REPAIR_ROUNDS {
            let mut changed = false;
            for mismatch in self.type_mismatches(&arguments) {
                let pointer = mismatch.location.as_str();
                let repair = match arguments.pointer(pointer).cloned() {
                    Some(Value::String(text)) => {
                        coerce_string(&text, mismatch.expected).map(|(value, kind)| {
                            let repair =
                                Repair::new(&mismatch.location, kind, &Value::String(text), &value);
                            if let Some(slot) = arguments.pointer_mut(pointer) {
                                *slot = value;
                            }
                            repair
                        })
                    }
                    Some(Value::Null) => self
                        .drop_optional_null(&mut arguments, &mismatch.location)
                        .then(|| {
                            Repair::new(
                                &mismatch.location,
                                RepairKind::DroppedNull,
                                &Value::Null,
                                &Value::Null,
                            )
                        }),
                    _ => None,
                };
                if let Some(repair) = repair {
                    repairs.push(repair);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        (arguments, repairs)
    }

    /// Every location where the schema rejected a value for its type, with
    /// the union of the types the schema would accept there. Inside `anyOf`
    /// and `oneOf`, only the alternative that is closest to passing counts.
    fn type_mismatches(&self, arguments: &Value) -> Vec<TypeMismatch> {
        let mut found: BTreeMap<String, TypeMismatch> = BTreeMap::new();
        for error in self.validator.iter_errors(arguments) {
            collect_type_mismatches(&error, &mut found);
        }
        found.into_values().collect()
    }

    /// Removes the `null` property at `location` when the schema does not
    /// require it. Returns whether it was removed.
    fn drop_optional_null(&self, arguments: &mut Value, location: &Location) -> bool {
        let segments: Vec<LocationSegment<'_>> = location.segments().collect();
        let Some((LocationSegment::Property(name), parent)) = segments.split_last() else {
            // Only object properties are optional; an array item is not.
            return false;
        };
        let parent_pointer = pointer_of(parent);
        let Some(Value::Object(object)) = arguments.pointer_mut(&parent_pointer) else {
            return false;
        };
        let Some(removed) = object.remove(name.as_ref()) else {
            return false;
        };
        if self.requires(arguments, &parent_pointer, name) {
            if let Some(Value::Object(object)) = arguments.pointer_mut(&parent_pointer) {
                object.insert(name.to_string(), removed);
            }
            return false;
        }
        true
    }

    /// Whether validating `arguments` reports `name` as a missing required
    /// property of the object at `parent`.
    fn requires(&self, arguments: &Value, parent: &str, name: &str) -> bool {
        fn visit(error: &ValidationError<'_>, parent: &str, name: &str) -> bool {
            match error.kind() {
                ValidationErrorKind::Required { property } => {
                    error.instance_path().as_str() == parent && property.as_str() == Some(name)
                }
                ValidationErrorKind::AnyOf { context }
                | ValidationErrorKind::OneOfNotValid { context } => context
                    .iter()
                    .flatten()
                    .any(|inner| visit(inner, parent, name)),
                _ => false,
            }
        }
        self.validator
            .iter_errors(arguments)
            .any(|error| visit(&error, parent, name))
    }
}

/// A location whose value has a type the schema rejects there.
struct TypeMismatch {
    location: Location,
    expected: JsonTypeSet,
}

/// Records each type error in `error` and in the alternatives below it, and
/// each `null` rejected by `enum` or `const`.
fn collect_type_mismatches(
    error: &ValidationError<'_>,
    found: &mut BTreeMap<String, TypeMismatch>,
) {
    match error.kind() {
        ValidationErrorKind::Type { kind } => {
            let expected = match kind {
                TypeKind::Single(single) => JsonTypeSet::from(*single),
                TypeKind::Multiple(set) => *set,
            };
            let location = error.instance_path();
            found
                .entry(location.as_str().to_owned())
                .and_modify(|mismatch| mismatch.expected = mismatch.expected.union(expected))
                .or_insert_with(|| TypeMismatch {
                    location: location.clone(),
                    expected,
                });
        }
        // A `null` that an `enum` or `const` rejects is as wrong as one the
        // `type` rejects; no type is expected, so only dropping it can help.
        ValidationErrorKind::Enum { .. } | ValidationErrorKind::Constant { .. }
            if error.instance().is_null() =>
        {
            let location = error.instance_path();
            found
                .entry(location.as_str().to_owned())
                .or_insert_with(|| TypeMismatch {
                    location: location.clone(),
                    expected: JsonTypeSet::empty(),
                });
        }
        // Repair toward one alternative only. Mixing fixes from several can
        // break a value that already suits the alternative the model meant.
        ValidationErrorKind::AnyOf { context } | ValidationErrorKind::OneOfNotValid { context } => {
            if let Some(branch) = context.iter().min_by_key(|branch| unfixable(branch)) {
                for inner in branch {
                    collect_type_mismatches(inner, found);
                }
            }
        }
        _ => {}
    }
}

/// How many of `errors` the repair pass cannot fix. The alternative with the
/// fewest is the one repairs aim at, and the first such on a tie.
fn unfixable(errors: &[ValidationError<'_>]) -> usize {
    errors
        .iter()
        .map(|error| match error.kind() {
            ValidationErrorKind::Type { kind } => match error.instance().as_ref() {
                Value::Null => 0,
                Value::String(text) => {
                    let expected = match kind {
                        TypeKind::Single(single) => JsonTypeSet::from(*single),
                        TypeKind::Multiple(set) => *set,
                    };
                    usize::from(coerce_string(text, expected).is_none())
                }
                _ => 1,
            },
            ValidationErrorKind::Enum { .. } | ValidationErrorKind::Constant { .. }
                if error.instance().is_null() =>
            {
                0
            }
            ValidationErrorKind::AnyOf { context }
            | ValidationErrorKind::OneOfNotValid { context } => context
                .iter()
                .map(|branch| unfixable(branch))
                .min()
                .unwrap_or(0),
            _ => 1,
        })
        .sum()
}

/// Parses `text` as JSON when the result has one of the `expected` types.
fn coerce_string(text: &str, expected: JsonTypeSet) -> Option<(Value, RepairKind)> {
    if expected.contains(JsonType::String) {
        return None;
    }
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    let kind = match &value {
        Value::Object(_) if expected.contains(JsonType::Object) => RepairKind::ParsedJsonString,
        Value::Array(_) if expected.contains(JsonType::Array) => RepairKind::ParsedJsonString,
        Value::Number(number)
            if expected.contains(JsonType::Number)
                || (expected.contains(JsonType::Integer)
                    && (number.is_i64() || number.is_u64())) =>
        {
            RepairKind::NumberFromString
        }
        Value::Bool(_) if expected.contains(JsonType::Boolean) => RepairKind::BooleanFromString,
        _ => return None,
    };
    Some((value, kind))
}

/// Arguments that passed validation, possibly after repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The arguments to give the tool.
    pub arguments: Value,
    /// The repairs made, in the order they were made. Empty when the
    /// arguments passed as sent.
    pub repairs: Vec<Repair>,
}

impl Checked {
    /// Whether any repair was needed.
    #[must_use]
    pub fn was_repaired(&self) -> bool {
        !self.repairs.is_empty()
    }

    /// The text of a note telling the model what was repaired, or `None`
    /// when nothing was.
    #[must_use]
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    pub fn note(&self) -> Option<String> {
        if self.repairs.is_empty() {
            return None;
        }
        let mut note = String::from("Verona repaired the tool arguments before running the tool:");
        for repair in &self.repairs {
            let _ = write!(note, "\n- {repair}");
        }
        Some(note)
    }
}

/// One fix the repair pass made to the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repair {
    /// The JSON Pointer of the repaired value, such as `/edits/0`.
    pub pointer: String,
    /// The same location written for the model, such as `arguments.edits[0]`.
    pub path: String,
    /// What was fixed.
    pub kind: RepairKind,
    /// What was received, abbreviated.
    pub received: String,
    /// What it became, abbreviated. Empty for [`RepairKind::DroppedNull`].
    pub repaired: String,
}

impl Repair {
    /// Describes a fix at `location` that turned `received` into `repaired`.
    fn new(location: &Location, kind: RepairKind, received: &Value, repaired: &Value) -> Self {
        Self {
            pointer: location.as_str().to_owned(),
            path: display_path(location),
            kind,
            received: preview(received),
            repaired: match kind {
                RepairKind::DroppedNull => String::new(),
                _ => preview(repaired),
            },
        }
    }
}

impl fmt::Display for Repair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = &self.path;
        match self.kind {
            RepairKind::ParsedJsonString => {
                write!(f, "{path}: parsed the string as JSON")
            }
            RepairKind::NumberFromString => {
                write!(
                    f,
                    "{path}: read the string {} as the number {}",
                    self.received, self.repaired
                )
            }
            RepairKind::BooleanFromString => {
                write!(
                    f,
                    "{path}: read the string {} as the boolean {}",
                    self.received, self.repaired
                )
            }
            RepairKind::DroppedNull => {
                write!(f, "{path}: removed null from an optional property")
            }
        }
    }
}

/// The kinds of fix the repair pass makes.
///
/// It serializes in snake case, such as `"parsed_json_string"`, which is how
/// an operation's authorization records a repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairKind {
    /// A string holding a JSON object or array, where the schema expects an
    /// object or array, was parsed.
    ParsedJsonString,
    /// A string holding a number, where the schema expects a number, was
    /// converted.
    NumberFromString,
    /// The string `"true"` or `"false"`, where the schema expects a boolean,
    /// was converted.
    BooleanFromString,
    /// `null` for an optional property that does not accept null was removed.
    DroppedNull,
}

/// Why a tool's arguments were rejected, written for the model.
///
/// Its `Display` text is meant to go back to the model as the tool's error
/// result:
///
/// ```text
/// The tool arguments do not match the tool's input schema:
/// - arguments.limit: expected integer, got string "ten"
/// - arguments: missing required property "path"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct ArgumentErrors {
    issues: Vec<ArgumentIssue>,
}

impl ArgumentErrors {
    /// Each problem found, in the order the validator reported them.
    #[must_use]
    pub fn issues(&self) -> &[ArgumentIssue] {
        &self.issues
    }
}

impl fmt::Display for ArgumentErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The tool arguments do not match the tool's input schema:")?;
        for issue in &self.issues {
            write!(f, "\n- {issue}")?;
        }
        Ok(())
    }
}

/// One problem with a tool's arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentIssue {
    /// The JSON Pointer of the offending value, such as `/edits/0`. Empty
    /// for the arguments object itself.
    pub pointer: String,
    /// The same location written for the model, such as `arguments.edits[0]`.
    pub path: String,
    /// What was expected there and what was received.
    pub message: String,
}

impl ArgumentIssue {
    fn from_error(error: &ValidationError<'_>) -> Self {
        let location = error.instance_path();
        Self {
            pointer: location.as_str().to_owned(),
            path: display_path(location),
            message: describe(error),
        }
    }
}

impl fmt::Display for ArgumentIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// What `error` expected, and what it received when that helps.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn describe(error: &ValidationError<'_>) -> String {
    let instance = error.instance();
    match error.kind() {
        ValidationErrorKind::Type { kind } => {
            format!(
                "expected {}, got {}",
                expected_type(kind),
                received(instance)
            )
        }
        ValidationErrorKind::Required { property } => {
            format!("missing required property {property}")
        }
        ValidationErrorKind::AdditionalProperties { unexpected }
        | ValidationErrorKind::UnevaluatedProperties { unexpected } => {
            let names = unexpected
                .iter()
                .map(|name| Value::from(name.as_str()).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            if unexpected.len() == 1 {
                format!("unexpected property {names}")
            } else {
                format!("unexpected properties {names}")
            }
        }
        ValidationErrorKind::Enum { options } => {
            let options = options.as_array().map_or_else(
                || preview(options),
                |options| options.iter().map(preview).collect::<Vec<_>>().join(", "),
            );
            format!("expected one of {options}, got {}", preview(instance))
        }
        ValidationErrorKind::Constant { expected_value } => {
            format!(
                "expected {}, got {}",
                preview(expected_value),
                preview(instance)
            )
        }
        ValidationErrorKind::AnyOf { context } | ValidationErrorKind::OneOfNotValid { context } => {
            let mut message = format!(
                "{} matches none of the {} allowed alternatives:",
                received(instance),
                context.len()
            );
            for (index, branch) in context.iter().take(MAX_ALTERNATIVES).enumerate() {
                if let Some(first) = branch.first() {
                    let issue = ArgumentIssue::from_error(first);
                    let _ = write!(message, "\n  - alternative {}: {issue}", index + 1);
                }
            }
            if context.len() > MAX_ALTERNATIVES {
                let _ = write!(
                    message,
                    "\n  - and {} more",
                    context.len() - MAX_ALTERNATIVES
                );
            }
            message
        }
        // The validator's own wording for the remaining keywords names the
        // limit; mask the value so a long string is not echoed back.
        _ => error.masked_with(received(instance)).to_string(),
    }
}

fn expected_type(kind: &TypeKind) -> String {
    match kind {
        TypeKind::Single(single) => single.as_str().to_owned(),
        TypeKind::Multiple(set) => set
            .iter()
            .map(JsonType::as_str)
            .collect::<Vec<_>>()
            .join(" or "),
    }
}

/// The type of `value` and an abbreviated rendering of it.
fn received(value: &Value) -> String {
    let kind = match value {
        Value::Null => return "null".to_owned(),
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    format!("{kind} {}", preview(value))
}

/// `value` as compact JSON, cut to [`PREVIEW_CHARS`] characters.
fn preview(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() <= PREVIEW_CHARS {
        text
    } else {
        let mut cut: String = text.chars().take(PREVIEW_CHARS).collect();
        cut.push('…');
        cut
    }
}

/// `location` written as the model would write it: `arguments`, then
/// `.name` for each identifier-like property, `["name"]` for any other
/// property, and `[index]` for array items.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn display_path(location: &Location) -> String {
    let mut path = String::from("arguments");
    for segment in location.segments() {
        match segment {
            LocationSegment::Index(index) => {
                let _ = write!(path, "[{index}]");
            }
            LocationSegment::Property(name) if is_identifier(&name) => {
                path.push('.');
                path.push_str(&name);
            }
            LocationSegment::Property(name) => {
                let _ = write!(path, "[{}]", Value::from(name.as_ref()));
            }
        }
    }
    path
}

/// Whether `name` can follow a `.` in a path without quoting.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The JSON Pointer for `segments`.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn pointer_of(segments: &[LocationSegment<'_>]) -> String {
    let mut pointer = String::new();
    for segment in segments {
        pointer.push('/');
        match segment {
            LocationSegment::Index(index) => {
                let _ = write!(pointer, "{index}");
            }
            LocationSegment::Property(name) => {
                for c in name.chars() {
                    match c {
                        '~' => pointer.push_str("~0"),
                        '/' => pointer.push_str("~1"),
                        c => pointer.push(c),
                    }
                }
            }
        }
    }
    pointer
}

/// Compiled schemas, one per distinct schema, shared across calls.
///
/// Tools advertise the same schema on every call, so the cache compiles each
/// once. It is keyed by the schema's JSON text, which makes a changed schema
/// (an MCP server updating a tool, say) compile afresh.
#[derive(Debug, Default)]
pub struct SchemaCache {
    compiled: RwLock<HashMap<String, Arc<CompiledSchema>>>,
    native: native::Cache,
}

impl SchemaCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The compiled form of `schema`, compiling it on first use.
    ///
    /// # Errors
    ///
    /// Returns the [`SchemaError`] from [`CompiledSchema::compile`]. A
    /// schema that fails to compile is not cached.
    pub fn get_or_compile(&self, schema: &Value) -> Result<Arc<CompiledSchema>, SchemaError> {
        let key = schema.to_string();
        if let Some(compiled) = self
            .compiled
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return Ok(Arc::clone(compiled));
        }
        let compiled = Arc::new(CompiledSchema::compile(schema)?);
        let mut map = self
            .compiled
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(Arc::clone(map.entry(key).or_insert(compiled)))
    }

    /// The number of schemas compiled so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.compiled
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
            + self.native.len()
    }

    /// Whether nothing has been compiled yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn compile(schema: &Value) -> CompiledSchema {
        CompiledSchema::compile(schema).unwrap()
    }

    /// A schema in the shape `input_schema_for` derives, with an array of
    /// objects, an optional integer, and a boolean.
    fn edit_schema() -> CompiledSchema {
        compile(&json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string"},
                            "new_string": {"type": "string"}
                        },
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    }
                },
                "context": {"type": "integer", "minimum": 0},
                "replace_all": {"type": "boolean"},
                "mode": {"enum": ["exact", "fuzzy"]}
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        }))
    }

    fn kinds(checked: &Checked) -> Vec<RepairKind> {
        checked.repairs.iter().map(|repair| repair.kind).collect()
    }

    #[test]
    fn valid_arguments_pass_unchanged() {
        let arguments = json!({"path": "a.rs", "edits": [], "context": 3});
        let checked = edit_schema().validate_or_repair(arguments.clone()).unwrap();
        assert_eq!(checked.arguments, arguments);
        assert!(!checked.was_repaired());
        assert_eq!(checked.note(), None);
    }

    #[test]
    fn repairs_stringified_arguments_object() {
        let sent = json!(r#"{"path": "a.rs", "edits": []}"#);
        let checked = edit_schema().validate_or_repair(sent).unwrap();
        assert_eq!(checked.arguments, json!({"path": "a.rs", "edits": []}));
        assert_eq!(kinds(&checked), [RepairKind::ParsedJsonString]);
        assert_eq!(checked.repairs[0].pointer, "");
        assert_eq!(
            checked.repairs[0].to_string(),
            "arguments: parsed the string as JSON"
        );
    }

    #[test]
    fn repairs_stringified_nested_array_and_its_contents() {
        // The array arrives as a string, and once parsed, the integer inside
        // the next round's view is a string too.
        let sent = json!({
            "path": "a.rs",
            "edits": r#"[{"old_string": "a", "new_string": "b"}]"#,
            "context": "2"
        });
        let checked = edit_schema().validate_or_repair(sent).unwrap();
        assert_eq!(
            checked.arguments,
            json!({
                "path": "a.rs",
                "edits": [{"old_string": "a", "new_string": "b"}],
                "context": 2
            })
        );
        assert_eq!(
            kinds(&checked),
            [RepairKind::NumberFromString, RepairKind::ParsedJsonString]
        );
    }

    #[test]
    fn repairs_number_sent_as_string() {
        let sent = json!({"path": "a.rs", "edits": [], "context": " 12 "});
        let checked = edit_schema().validate_or_repair(sent).unwrap();
        assert_eq!(checked.arguments["context"], json!(12));
        assert_eq!(kinds(&checked), [RepairKind::NumberFromString]);
        assert_eq!(
            checked.note().unwrap(),
            "Verona repaired the tool arguments before running the tool:\n\
             - arguments.context: read the string \" 12 \" as the number 12"
        );
    }

    #[test]
    fn does_not_turn_a_fraction_into_an_integer() {
        let sent = json!({"path": "a.rs", "edits": [], "context": "1.5"});
        let errors = edit_schema().validate_or_repair(sent).unwrap_err();
        assert_eq!(errors.issues()[0].pointer, "/context");
    }

    #[test]
    fn repairs_boolean_sent_as_string() {
        let sent = json!({"path": "a.rs", "edits": [], "replace_all": "true"});
        let checked = edit_schema().validate_or_repair(sent).unwrap();
        assert_eq!(checked.arguments["replace_all"], json!(true));
        assert_eq!(kinds(&checked), [RepairKind::BooleanFromString]);
        assert_eq!(
            checked.repairs[0].to_string(),
            "arguments.replace_all: read the string \"true\" as the boolean true"
        );
    }

    #[test]
    fn repairs_null_for_optional_property() {
        let sent = json!({"path": "a.rs", "edits": [], "context": null, "mode": null});
        let checked = edit_schema().validate_or_repair(sent).unwrap();
        assert_eq!(checked.arguments, json!({"path": "a.rs", "edits": []}));
        // `context` fails its `type` and `mode` its `enum`; both are dropped.
        assert_eq!(
            kinds(&checked),
            [RepairKind::DroppedNull, RepairKind::DroppedNull]
        );
        assert_eq!(
            checked.repairs[0].to_string(),
            "arguments.context: removed null from an optional property"
        );
    }

    #[test]
    fn keeps_null_for_required_property() {
        let sent = json!({"path": null, "edits": []});
        let errors = edit_schema().validate_or_repair(sent).unwrap_err();
        assert_eq!(
            errors.to_string(),
            "The tool arguments do not match the tool's input schema:\n\
             - arguments.path: expected string, got null"
        );
    }

    #[test]
    fn leaves_strings_alone_where_strings_are_allowed() {
        let schema = compile(&json!({
            "type": "object",
            "properties": {"value": {"type": ["string", "integer"]}}
        }));
        let checked = schema.validate_or_repair(json!({"value": "12"})).unwrap();
        assert_eq!(checked.arguments, json!({"value": "12"}));
        assert!(!checked.was_repaired());
    }

    #[test]
    fn repairs_through_refs_and_composition() {
        // The shape MCP servers send: 2020-12 with `$defs`, `$ref`, and an
        // optional field written as `anyOf` with null.
        let schema = compile(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "range": {"anyOf": [{"$ref": "#/$defs/range"}, {"type": "null"}]}
            },
            "$defs": {
                "range": {
                    "type": "object",
                    "properties": {
                        "start": {"type": "integer"},
                        "end": {"type": "integer"}
                    },
                    "required": ["start"]
                }
            }
        }));
        let sent = json!({"range": r#"{"start": "1", "end": 4}"#});
        let checked = schema.validate_or_repair(sent).unwrap();
        assert_eq!(checked.arguments, json!({"range": {"start": 1, "end": 4}}));
        assert_eq!(
            kinds(&checked),
            [RepairKind::ParsedJsonString, RepairKind::NumberFromString]
        );
    }

    #[test]
    fn repairs_toward_the_closest_alternative_only() {
        // `value` already suits the `text` alternative; converting it for the
        // `number` alternative would break the one the model meant.
        let schema = compile(&json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "text"},
                        "value": {"type": "string"},
                        "count": {"type": "integer"}
                    },
                    "required": ["kind", "value", "count"]
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "number"},
                        "value": {"type": "integer"},
                        "count": {"type": "integer"}
                    },
                    "required": ["kind", "value", "count"]
                }
            ]
        }));
        let sent = json!({"kind": "text", "value": "12", "count": "1"});
        let checked = schema.validate_or_repair(sent).unwrap();
        assert_eq!(
            checked.arguments,
            json!({"kind": "text", "value": "12", "count": 1})
        );
        assert_eq!(kinds(&checked), [RepairKind::NumberFromString]);
    }

    #[test]
    fn repairs_toward_a_later_alternative_that_fits() {
        // An optional object written with `null` first, as some MCP servers do.
        let schema = compile(&json!({
            "type": "object",
            "properties": {
                "range": {
                    "anyOf": [
                        {"type": "null"},
                        {"type": "object", "properties": {"start": {"type": "integer"}}}
                    ]
                }
            }
        }));
        let sent = json!({"range": r#"{"start": 3}"#});
        let checked = schema.validate_or_repair(sent).unwrap();
        assert_eq!(checked.arguments, json!({"range": {"start": 3}}));
        assert_eq!(kinds(&checked), [RepairKind::ParsedJsonString]);
    }

    #[test]
    fn accepts_draft_07_schemas() {
        let schema = compile(&json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {"n": {"type": "number"}},
            "definitions": {"unused": {"type": "string"}}
        }));
        let checked = schema.validate_or_repair(json!({"n": "2.5"})).unwrap();
        assert_eq!(checked.arguments, json!({"n": 2.5}));
    }

    #[test]
    fn reports_errors_for_the_model() {
        let sent = json!({
            "edits": [
                {"old_string": "a", "new_string": 7},
                {"old_string": "a", "new": "b"}
            ],
            "context": -1,
            "mode": "regex",
            "extra field": true
        });
        let errors = edit_schema().validate_or_repair(sent).unwrap_err();
        insta::assert_snapshot!(errors.to_string(), @r#"
        The tool arguments do not match the tool's input schema:
        - arguments: missing required property "path"
        - arguments.context: integer -1 is less than the minimum of 0
        - arguments.edits[0].new_string: expected string, got integer 7
        - arguments.edits[1]: missing required property "new_string"
        - arguments.edits[1]: unexpected property "new"
        - arguments.mode: expected one of "exact", "fuzzy", got "regex"
        - arguments: unexpected property "extra field"
        "#);
    }

    #[test]
    fn reports_failed_alternatives() {
        let schema = compile(&json!({
            "type": "object",
            "properties": {
                "target": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"kind": {"const": "file"}, "path": {"type": "string"}},
                            "required": ["kind", "path"]
                        },
                        {
                            "type": "object",
                            "properties": {"kind": {"const": "url"}, "url": {"type": "string"}},
                            "required": ["kind", "url"]
                        }
                    ]
                }
            }
        }));
        let errors = schema
            .validate_or_repair(json!({"target": {"kind": "file", "url": "x"}}))
            .unwrap_err();
        insta::assert_snapshot!(errors.to_string(), @r#"
        The tool arguments do not match the tool's input schema:
        - arguments.target: object {"kind":"file","url":"x"} matches none of the 2 allowed alternatives:
          - alternative 1: arguments.target: missing required property "path"
          - alternative 2: arguments.target.kind: expected "url", got "file"
        "#);
    }

    #[test]
    fn long_values_are_abbreviated() {
        let schema = compile(&json!({"type": "object", "properties": {"n": {"type": "integer"}}}));
        let errors = schema.validate(&json!({"n": "x".repeat(200)})).unwrap_err();
        insta::assert_snapshot!(errors.to_string(), @r#"
        The tool arguments do not match the tool's input schema:
        - arguments.n: expected integer, got string "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx…
        "#);
    }

    #[test]
    fn paths_quote_non_identifier_properties() {
        let schema = compile(&json!({
            "type": "object",
            "properties": {"a b": {"type": "array", "items": {"type": "integer"}}}
        }));
        let errors = schema.validate(&json!({"a b": [1, "x"]})).unwrap_err();
        assert_eq!(errors.issues()[0].path, "arguments[\"a b\"][1]");
        assert_eq!(errors.issues()[0].pointer, "/a b/1");
    }

    #[test]
    fn invalid_schemas_are_reported() {
        let error = CompiledSchema::compile(&json!({"type": 12})).unwrap_err();
        assert!(matches!(error, SchemaError::Invalid(_)));
    }

    #[test]
    fn unresolvable_refs_are_reported_not_fetched() {
        let error = CompiledSchema::compile(&json!({
            "properties": {"x": {"$ref": "https://example.com/schema.json"}}
        }))
        .unwrap_err();
        assert!(matches!(error, SchemaError::Reference(_)), "{error:?}");
    }

    #[test]
    fn cache_compiles_each_schema_once() {
        let cache = SchemaCache::new();
        assert!(cache.is_empty());
        let schema = json!({"type": "object"});
        let first = cache.get_or_compile(&schema).unwrap();
        let second = cache.get_or_compile(&schema).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(cache.len(), 1);
        cache.get_or_compile(&json!({"type": "array"})).unwrap();
        assert_eq!(cache.len(), 2);
        assert!(cache.get_or_compile(&json!({"type": 1})).is_err());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn repair_kinds_serialize_in_snake_case() {
        let kinds = [
            RepairKind::ParsedJsonString,
            RepairKind::NumberFromString,
            RepairKind::BooleanFromString,
            RepairKind::DroppedNull,
        ];
        assert_eq!(
            serde_json::to_value(kinds).unwrap(),
            json!([
                "parsed_json_string",
                "number_from_string",
                "boolean_from_string",
                "dropped_null"
            ])
        );
    }
}
