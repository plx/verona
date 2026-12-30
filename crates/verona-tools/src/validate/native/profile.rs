//! The native structural allowlist and offline reference graph (#1581).
//!
//! Inspect only schema positions. Index those positions before following
//! references, including unused definitions, and budget the entire expansion
//! before making even the first copy of a referenced schema.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::json::Budget;
use super::{CompiledSchema, Contract, SchemaIssue};
use crate::schema::child_pointer;

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";
const MAX_SCHEMAS: usize = 4096;
pub(super) const MAX_EXPANDED_BYTES: usize = 1024 * 1024;
const MAX_DEPTH: usize = 32;

type Result<T> = std::result::Result<T, SchemaIssue>;

pub(super) fn compile(canonical: Value) -> Result<Contract> {
    let mut index = Index::default();
    index.inspect("", &canonical, true)?;
    let mut limits = Limits {
        bytes: Budget::new(MAX_EXPANDED_BYTES),
        nodes: Budget::new(MAX_SCHEMAS),
    };
    for (pointer, node) in &index.roots {
        index.measure(pointer, node, &mut limits, MAX_DEPTH, &mut Vec::new())?;
    }
    // The validator's errors can include literal annotation values.
    jsonschema::draft202012::meta::validate(&canonical)
        .map_err(|error| malformed(error.instance_path().as_str()))?;
    let compiled = index.validator("", &canonical)?;
    for (pointer, node) in &index.roots {
        if node.get("default").is_some() || node.get("examples").is_some() {
            if pointer.is_empty() {
                check_annotations(pointer, node, &compiled)?;
            } else {
                check_annotations(pointer, node, &index.validator(pointer, node)?)?;
            }
        }
    }
    let semantic_metadata = index.semantic_metadata;
    Ok(Contract {
        canonical,
        compiled,
        semantic_metadata,
    })
}

fn check_annotations(pointer: &str, node: &Value, schema: &CompiledSchema) -> Result<()> {
    let check = |location: &str, value| {
        if schema.validator.is_valid(value) {
            Ok(())
        } else {
            Err(SchemaIssue::at(
                location,
                "annotation",
                "a value satisfying its own schema",
                "Correct the example or default.",
            ))
        }
    };
    if let Some(default) = node.get("default") {
        check(&child_pointer(pointer, "default"), default)?;
    }
    if let Some(examples) = node["examples"].as_array() {
        for (i, example) in examples.iter().enumerate() {
            check(&format!("{pointer}/examples/{i}"), example)?;
        }
    }
    Ok(())
}

fn malformed(pointer: &str) -> SchemaIssue {
    SchemaIssue::at(
        pointer,
        "malformed",
        "a native Draft 2020-12 schema",
        "Check the keyword and its value.",
    )
}

fn reference_error(pointer: &str) -> SchemaIssue {
    SchemaIssue::at(
        &child_pointer(pointer, "$ref"),
        "reference",
        "a local definition",
        "Use an acyclic #/$defs/ pointer to a schema in this document.",
    )
}

// A local reference is a URI fragment (RFC 6901 §6). Decode it once,
// before matching escaped JSON Pointer tokens against the schema index.
pub(super) fn local_pointer(reference: &Value) -> Option<Cow<'_, str>> {
    let fragment = reference.as_str()?.strip_prefix('#')?;
    let encoded = jsonschema::uri::EncodedString::new(fragment)?;
    // Invalid UTF-8 is an invalid reference. Keep its bytes out of diagnostics.
    let pointer = encoded.decode().to_string().ok()?;
    pointer.starts_with("/$defs/").then_some(pointer)
}

fn single_type(node: &Value) -> Option<&str> {
    match &node["type"] {
        Value::Array(types) if types.len() == 1 => types[0].as_str(),
        ty => ty.as_str(),
    }
}

pub(super) fn object_required(node: &Value) -> bool {
    single_type(node) == Some("object")
}

fn record_shape(pointer: &str, node: &Value) -> Result<()> {
    let name = single_type(node)
        .or_else(|| match node["type"].as_array()?.as_slice() {
            [a, b] if a == "null" => b.as_str(),
            [a, b] if b == "null" => a.as_str(),
            _ => None,
        })
        .ok_or_else(|| malformed(&child_pointer(pointer, "type")))?;
    if node
        .get("additionalProperties")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(malformed(&child_pointer(pointer, "additionalProperties")));
    }
    if name == "object" && node["additionalProperties"] != false {
        return Err(SchemaIssue::at(
            &child_pointer(pointer, "additionalProperties"),
            "open_record",
            "a closed record",
            "Set additionalProperties to false.",
        ));
    }
    if name == "array" && !node["items"].is_object() {
        return Err(malformed(&child_pointer(pointer, "items")));
    }
    if let Some(required) = node["required"].as_array() {
        for (i, key) in required.iter().enumerate() {
            if key
                .as_str()
                .and_then(|key| node["properties"].get(key))
                .is_none()
            {
                return Err(malformed(&format!("{pointer}/required/{i}")));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Index<'a> {
    // Keep annotation payloads and maps of property names out of this index.
    positions: BTreeMap<String, &'a Value>,
    // The root, each definition (even unused) and each annotated subschema.
    roots: Vec<(String, &'a Value)>,
    semantic_metadata: bool,
}

struct Limits {
    bytes: Budget,
    nodes: Budget,
}

impl<'a> Index<'a> {
    fn inspect(&mut self, pointer: &str, node: &'a Value, definition: bool) -> Result<()> {
        if self.positions.len() >= MAX_SCHEMAS || pointer.len() > 1024 {
            return Err(SchemaIssue::limit());
        }
        let fields = node.as_object().ok_or_else(|| malformed(pointer))?;
        self.positions.insert(pointer.to_owned(), node);
        if definition || fields.contains_key("default") || fields.contains_key("examples") {
            self.roots.push((pointer.to_owned(), node));
        }
        let reference = fields.contains_key("$ref");
        if !reference {
            record_shape(pointer, node)?;
        }
        for (keyword, value) in fields {
            match keyword.as_str() {
                "$schema" if pointer.is_empty() && value == DIALECT => {}
                "$ref" | "title" | "description" | "examples" | "default" | "format" => {}
                "x-verona" => {
                    if !value.is_object() {
                        return Err(malformed(&child_pointer(pointer, keyword)));
                    }
                    if value.get("required").is_some_and(|v| v != false) {
                        return Err(SchemaIssue::at(
                            &child_pointer(pointer, keyword),
                            "semantics_unavailable",
                            "optional semantic metadata",
                            "Required semantic checks are unavailable in profile v1.",
                        ));
                    }
                    self.semantic_metadata = true;
                }
                "$defs" | "properties"
                    if !reference || keyword == "$defs" && pointer.is_empty() =>
                {
                    let at = child_pointer(pointer, keyword);
                    for (name, child) in value.as_object().ok_or_else(|| malformed(&at))? {
                        self.inspect(&child_pointer(&at, name), child, keyword == "$defs")?;
                    }
                }
                "items" if !reference => {
                    self.inspect(&child_pointer(pointer, keyword), value, false)?;
                }
                "type"
                | "enum"
                | "const"
                | "required"
                | "additionalProperties"
                | "minItems"
                | "maxItems"
                | "minimum"
                | "maximum"
                | "exclusiveMinimum"
                | "exclusiveMaximum"
                | "minLength"
                | "maxLength"
                    if !reference => {}
                _ => {
                    return Err(SchemaIssue::at(
                        pointer,
                        "keyword",
                        "a supported schema keyword",
                        "Check the dialect, allowlist and reference siblings.",
                    ));
                }
            }
        }
        Ok(())
    }

    fn target(&self, pointer: &str, reference: &Value) -> Result<(&str, &'a Value)> {
        let target = local_pointer(reference)
            .and_then(|p| self.positions.get_key_value(p.as_ref()))
            .ok_or_else(|| reference_error(pointer))?;
        Ok((target.0, *target.1))
    }

    // Charge keys, literals and punctuation conservatively, including
    // annotations that a nearer reference may override.
    fn measure<'s>(
        &'s self,
        pointer: &str,
        node: &Value,
        limits: &mut Limits,
        depth: usize,
        stack: &mut Vec<&'s str>,
    ) -> Result<()> {
        if depth == 0 || !limits.nodes.spend(1) || !limits.bytes.spend(2) {
            return Err(SchemaIssue::limit());
        }
        let fields = node.as_object().ok_or_else(|| malformed(pointer))?;
        for (key, value) in fields {
            if !limits.bytes.charge(key) || !limits.bytes.spend(2) {
                return Err(SchemaIssue::limit());
            }
            match key.as_str() {
                "$defs" | "$schema" => {}
                "$ref" => {
                    let (name, target) = self.target(pointer, value)?;
                    if stack.contains(&name) {
                        return Err(reference_error(pointer));
                    }
                    stack.push(name);
                    self.measure(name, target, limits, depth - 1, stack)?;
                    stack.pop();
                }
                "items" => self.measure(
                    &child_pointer(pointer, key),
                    value,
                    limits,
                    depth - 1,
                    stack,
                )?,
                "properties" => {
                    if !limits.bytes.spend(2) {
                        return Err(SchemaIssue::limit());
                    }
                    let at = child_pointer(pointer, key);
                    for (name, child) in value.as_object().ok_or_else(|| malformed(&at))? {
                        if !limits.bytes.charge(name) || !limits.bytes.spend(2) {
                            return Err(SchemaIssue::limit());
                        }
                        self.measure(&child_pointer(&at, name), child, limits, depth - 1, stack)?;
                    }
                }
                _ if !limits.bytes.charge(value) => return Err(SchemaIssue::limit()),
                _ => {}
            }
        }
        Ok(())
    }

    fn validator(&self, pointer: &str, node: &Value) -> Result<CompiledSchema> {
        // Earlier passes checked the original positions. Do not propagate
        // a compiler message that might echo author-supplied contents.
        CompiledSchema::compile(&Value::Object(self.inline(node)?))
            .map_err(|_sensitive| malformed(pointer))
    }

    fn inline(&self, node: &Value) -> Result<Map<String, Value>> {
        let mut result = if let Some(reference) = node.get("$ref") {
            let (_, target) = self.target("", reference)?;
            self.inline(target)?
        } else {
            Map::new()
        };
        for (key, value) in node.as_object().ok_or_else(|| malformed(""))? {
            let expanded = match key.as_str() {
                "$defs" | "$schema" | "$ref" => continue,
                "properties" => {
                    let mut properties = Map::new();
                    for (name, child) in value.as_object().ok_or_else(|| malformed(""))? {
                        properties.insert(name.clone(), Value::Object(self.inline(child)?));
                    }
                    Value::Object(properties)
                }
                "items" => Value::Object(self.inline(value)?),
                _ => value.clone(),
            };
            result.insert(key.clone(), expanded);
        }
        Ok(result)
    }
}
