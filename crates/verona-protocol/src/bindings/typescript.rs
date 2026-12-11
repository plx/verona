//! Render Rust payload declarations with ts-rs and the shared wire envelope schema (#292).

use super::{Config, Declarations, Roots, TS, Value, Write, command_methods};

struct Envelopes<'a> {
    schema: &'a Value,
    payloads: &'a std::collections::BTreeMap<String, String>,
}

impl Envelopes<'_> {
    // Only the outer wire shapes need composition. Named Rust payloads use
    // their own ts-rs declarations, including serde tagging and renaming.
    fn ty(&self, schema: &Value) -> String {
        if schema == true {
            return "unknown".into();
        }
        if let Some(reference) = schema["$ref"].as_str() {
            let name = reference
                .strip_prefix("#/$defs/")
                .expect("local schema reference");
            if self.payloads.contains_key(name)
                || ["Request", "Notification", "Reply", "RpcId"].contains(&name)
            {
                return name.to_owned();
            }
            // The model's generated identifiers and sequence numbers already
            // specify their string or number representation in JSON Schema.
            return self.ty(&self.schema["$defs"][name]);
        }
        if let Some(literal) = schema.get("const") {
            return literal.to_string();
        }
        if let Some(union) = schema["oneOf"]
            .as_array()
            .or_else(|| schema["anyOf"].as_array())
        {
            return union
                .iter()
                .map(|variant| self.ty(variant))
                .collect::<Vec<_>>()
                .join(" | ");
        }
        if let Some(types) = schema["type"].as_array() {
            return types
                .iter()
                .map(|ty| Self::scalar(ty.as_str().expect("type name")))
                .collect::<Vec<_>>()
                .join(" | ");
        }
        match schema["type"].as_str().expect("explicit wire shape") {
            "object" => self.object(schema),
            "array" => {
                let item = self.ty(&schema["items"]);
                if schema["minItems"] == 1 {
                    format!("[{item}, ...Array<{item}>]")
                } else {
                    format!("Array<{item}>")
                }
            }
            ty => Self::scalar(ty).into(),
        }
    }

    fn scalar(ty: &str) -> &'static str {
        match ty {
            "integer" | "number" => "number",
            "string" => "string",
            "null" => "null",
            "boolean" => "boolean",
            other => panic!("unhandled scalar in the wire schema: {other}"),
        }
    }

    fn object(&self, schema: &Value) -> String {
        let required = schema["required"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut fields = Vec::new();
        for (name, field) in schema["properties"]
            .as_object()
            .expect("wire object properties")
        {
            let optional = if required.iter().any(|key| key == name) {
                ""
            } else {
                "?"
            };
            fields.push(format!(
                "{}{optional}: {}",
                serde_json::to_string(name).unwrap(),
                self.ty(field)
            ));
        }
        if let Some(forbidden) = schema["not"]["required"].as_array() {
            assert_eq!(
                forbidden.len(),
                1,
                "wire schemas prohibit one field per constraint"
            );
            fields.push(format!("{}?: never", forbidden[0]));
        }
        format!("{{ {} }}", fields.join("; "))
    }

    fn alias(&self, text: &mut String, name: &str, shape: &Value) {
        if let Some(variants) = shape["oneOf"].as_array() {
            writeln!(text, "export type {name} =").unwrap();
            for variant in variants {
                writeln!(text, "    | {}", self.ty(variant)).unwrap();
            }
            text.truncate(text.trim_end().len());
            text.push_str(";\n\n");
        } else {
            writeln!(text, "export type {name} = {};\n", self.ty(shape)).unwrap();
        }
    }
}

pub(super) fn generate(schema: &Value) -> String {
    let mut declarations = Declarations {
        // Protocol integers travel as JSON numbers, including u64 and i64.
        config: Config::new().with_large_int("number"),
        types: std::collections::BTreeMap::new(),
    };
    Roots::visit_dependencies(&mut declarations);
    let envelopes = Envelopes {
        schema,
        payloads: &declarations.types,
    };
    let mut text =
        String::from("// Generated from verona-protocol by `just protocol-bindings`.\n\n");
    for declaration in declarations.types.values() {
        text.push_str("export ");
        for line in declaration.lines() {
            writeln!(text, "{}", line.trim_end()).unwrap();
        }
        text.push('\n');
    }
    let command_names = command_methods()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(" | ");
    writeln!(text, "export type CommandMethod = {command_names};\n").unwrap();
    for name in ["RpcId", "Request", "Notification", "Reply"] {
        envelopes.alias(&mut text, name, &schema["$defs"][name]);
    }
    envelopes.alias(&mut text, "Frame", schema);
    text.truncate(text.trim_end().len());
    text.push('\n');
    text
}
