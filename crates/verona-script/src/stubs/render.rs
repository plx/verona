//! Project local tool schemas into type-checker declarations (#211).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use serde_json::Value;
use verona_tools::{
    schema::{SchemaError, SchemaSubset},
    tool::ToolDefinition,
};

pub(super) fn declaration(function: &str, tool: &ToolDefinition) -> Result<String, SchemaError> {
    let subset = SchemaSubset::full("Monty").with_inlined_refs();
    let input = subset.apply(&tool.input_schema)?.schema;
    let mut writer = Writer {
        function,
        next: 0,
        text: String::new(),
        input: true,
        array_defined: false,
    };
    let parameters = writer.parameters(&input);
    writer.input = false;
    let output = match &tool.output_schema {
        Some(schema) => writer.annotation(&subset.apply(schema)?.schema),
        None => "Any".into(),
    };
    Ok(format!(
        "{}async def {function}({parameters}) -> {output}: ...\n",
        writer.text
    ))
}

struct Writer<'a> {
    function: &'a str,
    next: usize,
    text: String,
    input: bool,
    array_defined: bool,
}

// Project allOf object fields together. Intersections and all non-type
// constraints are still checked by the host against the original schema.
#[derive(Default)]
struct Object<'a> {
    requires_mapping: bool,
    fields: BTreeMap<&'a str, &'a Value>,
    required: BTreeSet<&'a str>,
    extra: Option<&'a Value>,
    patterns: bool,
}

impl<'a> Object<'a> {
    fn collect(&mut self, schema: &'a Value) {
        self.requires_mapping |= schema.get("type").and_then(Value::as_str) == Some("object");
        for part in array(schema, "allOf") {
            self.collect(part);
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            self.fields
                .extend(properties.iter().map(|(k, v)| (k.as_str(), v)));
        }
        for key in array(schema, "required").iter().filter_map(Value::as_str) {
            self.fields.entry(key).or_insert(&Value::Null);
            self.required.insert(key);
        }
        if let Some(extra) = schema.get("additionalProperties") {
            self.extra = Some(extra);
        }
        self.patterns |= schema
            .get("patternProperties")
            .and_then(Value::as_object)
            .is_some_and(|patterns| !patterns.is_empty());
    }

    fn additional(&self) -> &'a Value {
        // A pattern can permit a key even in an otherwise closed object.
        // Only the original validator can assign a type by a key regex.
        if self.patterns {
            &Value::Bool(true)
        } else {
            self.extra.unwrap_or(&Value::Bool(true))
        }
    }
}

impl Writer<'_> {
    // The interpreter accepts keyword arguments or one positional dictionary.
    // Preserve the exact JSON keys of objects that cannot be spelled as kwargs.
    fn parameters(&mut self, schema: &Value) -> String {
        let mut object = Object::default();
        object.collect(schema);
        if !alternatives(schema).is_empty() {
            let annotation = self.annotation(schema);
            return format!("arguments: {annotation}, /");
        }
        // The host call convention itself requires a dictionary at the root.
        if object.fields.keys().any(|key| !keyword_candidate(key)) {
            return format!("arguments: {}, /", self.dictionary(&object));
        }
        let mut params = Vec::new();
        if !object.fields.is_empty() {
            params.push("*".to_owned());
        }
        for (key, field) in &object.fields {
            let annotation = self.annotation(field);
            let default = if object.required.contains(key) {
                ""
            } else {
                " = ..."
            };
            params.push(format!("{key}: {annotation}{default}"));
        }
        if object.additional() != &Value::Bool(false) {
            let mut name = "extra".to_owned();
            while object.fields.contains_key(name.as_str()) {
                name.push('_');
            }
            let annotation = self.annotation(object.additional());
            params.push(format!("**{name}: {annotation}"));
        }
        params.join(", ")
    }

    fn annotation(&mut self, schema: &Value) -> String {
        if schema == &Value::Bool(false) {
            return "Never".into();
        }
        if let Some(values) = literals(schema) {
            return format!("Literal[{values}]");
        }
        let choices = alternatives(schema);
        if !choices.is_empty() {
            return union(choices.iter().map(|part| self.annotation(part)));
        }
        if let Some(types) = schema.get("type").and_then(Value::as_array) {
            return union(
                types
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|ty| self.kind(schema, ty)),
            );
        }
        if let Some(ty) = schema.get("type").and_then(Value::as_str) {
            return self.kind(schema, ty);
        }
        let mut object = Object::default();
        object.collect(schema);
        // An allOf conjunct may require an object. Properties and required
        // alone constrain only objects and still admit every non-object.
        if object.requires_mapping {
            return self.dictionary(&object);
        }
        // Recursion left by the local reference resolver is opaque here.
        // The full schema validator still checks it on a materialized call.
        array(schema, "allOf")
            .iter()
            .map(|part| self.annotation(part))
            .find(|ty| ty != "Any")
            .unwrap_or_else(|| "Any".into())
    }

    fn kind(&mut self, schema: &Value, ty: &str) -> String {
        match ty {
            "integer" => "int".into(),
            "number" => "float".into(),
            "boolean" => "bool".into(),
            "string" => "str".into(),
            "null" => "None".into(),
            "array" => self.array(schema),
            "object" => {
                let mut object = Object::default();
                object.collect(schema);
                self.dictionary(&object)
            }
            _ => "Any".into(),
        }
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn array(&mut self, schema: &Value) -> String {
        let item = if array(schema, "prefixItems").is_empty() {
            self.annotation(&schema["items"])
        } else {
            // With a tuple prefix, items only constrains the suffix.
            // The original validator checks each index.
            "Any".to_owned()
        };
        if !self.input {
            // Host replies always decode into Python lists.
            return format!("list[{item}]");
        }
        // A single generic alias keeps nested arrays linear in schema depth.
        let name = format!("_array_{}", self.function);
        if !self.array_defined {
            let _ = writeln!(self.text, "type {name}[T] = list[T] | tuple[T, ...]");
            self.array_defined = true;
        }
        format!("{name}[{item}]")
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String cannot fail"
    )]
    fn dictionary(&mut self, object: &Object<'_>) -> String {
        if object.fields.is_empty() {
            let value = self.annotation(object.additional());
            return format!("dict[str, {value}]");
        }
        let mut fields = Vec::new();
        for (key, field) in &object.fields {
            let annotation = self.annotation(field);
            let ty = if object.required.contains(key) {
                annotation
            } else {
                format!("NotRequired[{annotation}]")
            };
            // Functional TypedDict accepts arbitrary JSON keys. Never put an
            // unquoted property name or schema description into Python.
            fields.push(format!("{}: {ty}", Value::from(*key)));
        }
        // A bare TypedDict rejects extra keys in a literal. JSON Schema
        // allows arbitrary values by default and may type the extra keys.
        let extra = match object.additional() {
            Value::Bool(false) => String::new(),
            schema => format!(", extra_items={}", self.annotation(schema)),
        };
        let name = format!("_{}_{}", self.function, self.next);
        self.next += 1;
        let _ = writeln!(
            self.text,
            "{name} = TypedDict(\"{name}\", {{{}}}{extra})",
            fields.join(", ")
        );
        name
    }
}

fn array<'a>(schema: &'a Value, key: &str) -> &'a [Value] {
    schema
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn alternatives(schema: &Value) -> &[Value] {
    let choices = array(schema, "oneOf");
    if choices.is_empty() {
        array(schema, "anyOf")
    } else {
        choices
    }
}

fn union(values: impl Iterator<Item = String>) -> String {
    let values = values.collect::<BTreeSet<_>>();
    if values.is_empty() || values.contains("Any") {
        "Any".into()
    } else {
        values.into_iter().collect::<Vec<_>>().join(" | ")
    }
}

fn literals(schema: &Value) -> Option<String> {
    let values = schema
        .get("const")
        .map_or_else(|| array(schema, "enum"), std::slice::from_ref);
    if values.is_empty() {
        return None;
    }
    let mut labels = Vec::new();
    for value in values {
        labels.push(match value {
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            Value::Null => "None".to_owned(),
            Value::String(_) => value.to_string(),
            Value::Number(n) if n.is_i64() => n.to_string(),
            _ => return None,
        });
    }
    Some(labels.join(", "))
}

fn keyword_candidate(key: &str) -> bool {
    const RESERVED: &str = "False None True and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield __debug__";
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !RESERVED.split_whitespace().any(|word| word == key)
}
