//! Lower the native JSON-output grammar for Messages and Responses (#259).
//!
//! The original schema remains in the system instructions and is checked by
//! the engine. Open dictionaries and complex compositions use
//! those instructions. The native subset covers typed values, declared objects,
//! arrays, scalar enums and unions. Extra numeric and length bounds remain
//! enforced locally, as recommended by the Messages structured-output guide.

use serde_json::{Map, Value};

/// Native structured-output grammar used by an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Anthropic Messages permits optional properties and non-object roots.
    Messages,
    /// OpenAI Responses requires an object root and all properties required.
    Responses,
}

/// Produce a native schema for the representable subset. A caller can use
/// the original schema in the prompt when the native grammar is unavailable.
/// Always validate the final value against the original schema.
#[must_use]
pub fn grammar(schema: &Value, dialect: Dialect) -> Option<Value> {
    if dialect == Dialect::Responses && schema.get("type").and_then(Value::as_str) != Some("object")
    {
        return None;
    }
    let mut budget = Budget {
        root: schema,
        dialect,
        references: Vec::new(),
        // Bound expansion when several fields reuse nested definitions.
        remaining: 512,
        optional: if dialect == Dialect::Messages { 24 } else { 0 },
        unions: 16,
    };
    budget.lower(
        schema,
        if dialect == Dialect::Responses {
            10
        } else {
            128
        },
    )
}

struct Budget<'a> {
    root: &'a Value,
    dialect: Dialect,
    references: Vec<&'a str>,
    remaining: usize,
    optional: usize,
    unions: usize,
}

impl<'a> Budget<'a> {
    fn lower(&mut self, schema: &'a Value, depth: u8) -> Option<Value> {
        self.remaining = self.remaining.checked_sub(1)?;
        let fields = schema.as_object()?;
        if let Some(reference) = fields.get("$ref") {
            return self.reference(fields, reference, depth);
        }
        if self.dialect == Dialect::Responses
            && (fields.get("type").is_none() && !fields.contains_key("anyOf")
                || fields.get("type").is_some_and(|t| t == "array")
                    && !fields.contains_key("items"))
        {
            return None;
        }
        let mut out = Map::new();
        if let Some(alts) = fields.get("anyOf") {
            if fields
                .keys()
                .any(|k| !matches!(k.as_str(), "anyOf" | "title" | "description" | "$schema"))
            {
                return None;
            }
            self.unions = self.unions.checked_sub(1)?;
            let alternatives = alts
                .as_array()?
                .iter()
                .map(|a| self.lower(a, depth.checked_sub(1)?))
                .collect::<Option<Vec<_>>>()?;
            out.insert("anyOf".into(), Value::Array(alternatives));
        }
        for (key, value) in fields {
            match key.as_str() {
                "type" | "title" | "description" | "required" => {
                    if key == "type" && value.is_array() {
                        self.unions = self.unions.checked_sub(1)?;
                    }
                    out.insert(key.clone(), value.clone());
                }
                "enum"
                    if value
                        .as_array()?
                        .iter()
                        .all(|v| !v.is_array() && !v.is_object()) =>
                {
                    out.insert(key.clone(), value.clone());
                }
                "const" if !value.is_object() && !value.is_array() => {
                    out.insert(key.clone(), value.clone());
                }
                "properties" => {
                    let properties = value.as_object()?;
                    let required = fields.get("required").and_then(Value::as_array);
                    let mut lowered = Map::new();
                    for (name, property) in properties {
                        if !required.is_some_and(|r| r.iter().any(|v| v.as_str() == Some(name))) {
                            self.optional = self.optional.checked_sub(1)?;
                        }
                        lowered.insert(name.clone(), self.lower(property, depth.checked_sub(1)?)?);
                    }
                    out.insert(key.clone(), Value::Object(lowered));
                }
                "items" => {
                    out.insert(key.clone(), self.lower(value, depth.checked_sub(1)?)?);
                }
                "additionalProperties" if value == false => {
                    out.insert(key.clone(), Value::Bool(false));
                }
                "$schema" | "$defs" | "definitions" | "anyOf" | "minimum" | "exclusiveMinimum"
                | "maximum" | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength"
                | "minItems" | "maxItems" | "format" | "pattern" => {}
                _ => return None,
            }
        }
        Self::close_object(fields, &mut out)?;
        if !["type", "anyOf", "enum", "const"]
            .iter()
            .any(|key| out.contains_key(*key))
        {
            return None;
        }
        Some(Value::Object(out))
    }

    fn reference(
        &mut self,
        fields: &Map<String, Value>,
        reference: &'a Value,
        depth: u8,
    ) -> Option<Value> {
        let pointer = reference.as_str()?.strip_prefix('#')?;
        if fields.keys().any(|k| {
            !matches!(
                k.as_str(),
                "$ref" | "$schema" | "$defs" | "definitions" | "title" | "description"
            )
        }) || self.references.contains(&pointer)
        {
            return None;
        }
        let target = self.root.pointer(pointer)?;
        self.references.push(pointer);
        let lowered = self.lower(target, depth);
        self.references.pop();
        lowered
    }

    fn close_object(fields: &Map<String, Value>, out: &mut Map<String, Value>) -> Option<()> {
        let types = fields.get("type");
        let is_object = types.is_some_and(|t| {
            t == "object"
                || t.as_array()
                    .is_some_and(|a| a.iter().any(|i| i == "object"))
        });
        if is_object && !out.contains_key("additionalProperties") {
            // The Messages grammar requires closed objects. Use declared fields
            // when supplied, leaving arbitrary-key dictionaries to local validation.
            let properties = fields.get("properties")?.as_object()?;
            if properties.is_empty()
                || fields
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|names| {
                        names
                            .iter()
                            .any(|n| !n.as_str().is_some_and(|k| properties.contains_key(k)))
                    })
            {
                return None;
            }
            out.insert("additionalProperties".into(), Value::Bool(false));
        }

        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declared_fields_unions_and_local_references_get_a_native_grammar() {
        let schema = json!({"$defs":{"number":{"type":"integer","minimum":1}},
            "type":"object","properties":{"list":{"type":"array","items":{"$ref":"#/$defs/number"}},
            "status":{"anyOf":[{"enum":["ready","done"]},{"type":"null"}]}},"required":["list"]});
        assert_eq!(
            grammar(&schema, Dialect::Messages),
            Some(json!({"type":"object","additionalProperties":false,
            "properties":{"list":{"type":"array","items":{"type":"integer"}},
            "status":{"anyOf":[{"enum":["ready","done"]},{"type":"null"}]}},"required":["list"]}))
        );
        assert_eq!(schema["$defs"]["number"]["minimum"], 1);
    }

    #[test]
    fn unsupported_and_expensive_grammars_use_the_prompt() {
        for schema in [
            json!({"$ref":"#"}),
            json!({"type":"object","additionalProperties":{"type":"string"}}),
            json!({"type":"object"}),
            json!({"oneOf":[{"type":"number"},{"type":"string"}]}),
            json!({"type":"object","properties":{"a":{"type":"string"}},"required":["another"]}),
            json!({"type":"integer","anyOf":[{"const":1}]}),
        ] {
            assert_eq!(grammar(&schema, Dialect::Messages), None, "{schema}");
        }
        let properties: Map<_, _> = (0..25)
            .map(|n| (format!("field{n}"), json!({"type":"string"})))
            .collect();
        assert_eq!(
            grammar(
                &json!({"type":"object","properties":properties}),
                Dialect::Messages
            ),
            None
        );
    }
}
