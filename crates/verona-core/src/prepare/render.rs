//! Caller-owned contexts for native commands and result views (#1584).
//!
//! The host binds a declared schema with
//! [`super::packages::PreparedPackages::bind_schema`] and selects a template
//! profile. Only the resulting closed context reaches the renderer. A
//! successful view is plain text, never evidence or a control message.

use serde_json::{Map, Value, json};
use verona_prompt::{
    registry::{ProfileError, ProfileTemplate},
    template::RenderProfile,
};
use verona_tools::validate::{NativeSchema, NativeSchemaError, SchemaBoundary, SchemaCache};
use verona_types::{
    Blake3Digest,
    resource::{ResourceLabel, ResourceName},
};

/// Host metadata kept separate from the successful tool value. The host
/// controls selection and reports omissions independently of the template.
#[derive(Clone, Copy, Debug)]
pub struct ViewFacts<'a> {
    /// Logical tool name.
    pub tool: &'a ResourceName,
    /// Selected mode, including `default` for the bare tool.
    pub mode: &'a ResourceName,
    /// Number of windows selected by the host.
    pub shown_windows: usize,
    /// Number the host omitted, or unknown.
    pub omitted_windows: Option<usize>,
}

/// A rejected binding or render. Invalid inputs never reach expansion.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// The profile, input schema or caller does not match.
    #[error("{profile:?} template {label} at {revision} cannot accept this context")]
    Profile {
        /// Profile selected at registration.
        profile: RenderProfile,
        /// Bound resource.
        label: Box<ResourceLabel>,
        /// Host-supplied revision.
        revision: Blake3Digest,
    },
    /// Encoding a host-built contract failed.
    #[error("encoding the rendering contract failed")]
    Encode(#[from] serde_json::Error),
    /// A native schema rejected the definition or context.
    #[error(transparent)]
    Schema(#[from] NativeSchemaError),
    /// Expansion failed after successful validation.
    #[error(transparent)]
    Expansion(#[from] ProfileError),
}

impl RenderError {
    fn profile(template: &ProfileTemplate) -> Self {
        Self::Profile {
            profile: template.profile(),
            label: Box::new(template.label().clone()),
            revision: template.revision(),
        }
    }
}

/// One immutable text template paired with its complete context contract.
#[derive(Debug, Clone)]
pub struct CheckedTemplate {
    template: ProfileTemplate,
    input: NativeSchema,
    context: NativeSchema,
}

impl CheckedTemplate {
    /// Compile a closed context around the schema selected by the command
    /// or tool mode. Bind both identities, including private templates and
    /// the profile version, independently of the inputs of any one render.
    ///
    /// # Errors
    ///
    /// Refuses an incompatible input schema or an invalid assembled contract.
    pub fn bind(
        cache: &SchemaCache,
        template: ProfileTemplate,
        input: &NativeSchema,
    ) -> Result<Self, RenderError> {
        let (field, fields) = match (template.profile(), input.boundary()) {
            (RenderProfile::Command, SchemaBoundary::Parameters) => {
                ("params", json!({"params":null}))
            }
            (RenderProfile::View, SchemaBoundary::Success) => (
                "result",
                json!({
                    "result":null,
                    "invocation": {
                        "type":"object", "additionalProperties":false,
                        "required":["tool","mode"],
                        "properties":{
                            "tool":{"type":"string","minLength":1},
                            "mode":{"type":"string","minLength":1}
                        }
                    },
                    "presentation": {
                        "type":"object", "additionalProperties":false,
                        "required":["shown_windows","omitted_windows"],
                        "properties":{
                            "shown_windows":{"type":"integer","minimum":0},
                            "omitted_windows":{"type":["integer","null"],"minimum":0}
                        }
                    }
                }),
            ),
            _ => return Err(RenderError::profile(&template)),
        };
        let contract = json!({
            "type":"object", "additionalProperties":false,
            "properties":fields, "required":template.profile().fields(),
        });
        let prefix = template.profile() == RenderProfile::View
            && input
                .inlined()
                .pointer("/properties/windows/items")
                .is_some();
        // Version the host projection separately from the full success
        // contract. Ordinary views and commands retain their original keys.
        let binding = if prefix {
            "result.windows-prefix-v1"
        } else {
            field
        };
        let revision = Blake3Digest::of(&serde_json::to_vec(&(
            template.profile().version(),
            template.label(),
            template.revision(),
            template.template_ref(),
            template.dependencies(),
            input.label(),
            input.revision(),
            input.inlined(),
            binding,
            &contract,
        ))?);
        let source = serde_json::to_vec(&contract)?;
        let context = if prefix {
            cache.embedded_prefix_context(
                template.label(),
                revision,
                &source,
                field,
                input,
                "windows",
            )?
        } else {
            cache.embedded_context(template.label(), revision, &source, field, input)?
        };
        Ok(Self {
            template,
            input: input.clone(),
            context,
        })
    }

    /// The versioned rendering identity, including the context contract.
    #[must_use]
    pub const fn revision(&self) -> Blake3Digest {
        self.context.revision()
    }

    /// Original host-selected template and its source references.
    #[must_use]
    pub const fn template(&self) -> &ProfileTemplate {
        &self.template
    }

    /// Bound parameter or success contract. A mode selecting a view must
    /// check its label, revision, canonical schema and boundary.
    #[must_use]
    pub const fn input(&self) -> &NativeSchema {
        &self.input
    }

    /// Expand a command's named parameters without any view metadata.
    ///
    /// # Errors
    ///
    /// Refuses a view, an invalid parameter record or a failed expansion.
    pub fn render_command(&self, params: Value) -> Result<String, RenderError> {
        if self.template.profile() != RenderProfile::Command {
            return Err(RenderError::profile(&self.template));
        }
        self.render(Map::from_iter([("params".into(), params)]))
    }

    /// Present a successful result alongside the host's invocation and
    /// presentation facts. A field in `result` can never replace either.
    /// Supply the complete success so callers cannot substitute an
    /// unchecked prefix for the authoritative result.
    ///
    /// # Errors
    ///
    /// Refuses a command, an invalid result or a failed expansion.
    pub fn render_view(&self, result: Value, facts: ViewFacts<'_>) -> Result<String, RenderError> {
        if self.template.profile() != RenderProfile::View {
            return Err(RenderError::profile(&self.template));
        }
        self.input.validate(&result)?;
        self.render_projection(result, facts)
    }

    // Only DisplayPlan can supply a shorter window list after retaining
    // or reading the complete result under its original success contract.
    pub(super) fn render_projection(
        &self,
        result: Value,
        facts: ViewFacts<'_>,
    ) -> Result<String, RenderError> {
        if self.template.profile() != RenderProfile::View {
            return Err(RenderError::profile(&self.template));
        }
        let invocation = json!({"tool":facts.tool,"mode":facts.mode});
        let presentation = json!({
            "shown_windows":facts.shown_windows,
            "omitted_windows":facts.omitted_windows,
        });
        self.render(Map::from_iter([
            ("result".into(), result),
            ("invocation".into(), invocation),
            ("presentation".into(), presentation),
        ]))
    }

    fn render(&self, fields: Map<String, Value>) -> Result<String, RenderError> {
        // Move payloads into the record so even extremely nested caller
        // data reaches the native size and depth checks before serialization.
        let context = Value::Object(fields);
        self.context.validate(&context)?;
        Ok(self.template.render(&context)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_prompt::{registry::TemplateSource, template::TemplateId};

    fn template(profile: RenderProfile, text: &str) -> ProfileTemplate {
        ProfileTemplate::register(
            profile,
            "@workspace//demo:entry".parse().unwrap(),
            Blake3Digest::of(b"package"),
            TemplateSource {
                id: &TemplateId::new("entry.md").unwrap(),
                text,
            },
            &[],
        )
        .unwrap()
    }

    fn schema(
        cache: &SchemaCache,
        boundary: SchemaBoundary,
        revision: &[u8],
        document: &Value,
    ) -> NativeSchema {
        cache
            .native(
                &"@workspace//demo:payload".parse().unwrap(),
                Blake3Digest::of(revision),
                boundary,
                &serde_json::to_vec(document).unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn local_definitions_can_expand_beyond_the_schema_source_limit_in_both_profiles() {
        let cache = SchemaCache::new();
        let source = json!({
            "type":"object", "additionalProperties":false,
            "$defs":{"text":{"type":"string","description":"x".repeat(100_000)}},
            "properties":{
                "a":{"$ref":"#/$defs/text"},
                "b":{"$ref":"#/$defs/text"},
                "c":{"$ref":"#/$defs/text"}
            }
        });
        let params = schema(&cache, SchemaBoundary::Parameters, b"params", &source);
        let command = CheckedTemplate::bind(
            &cache,
            template(RenderProfile::Command, "{{ params.a }}"),
            &params,
        )
        .unwrap();
        assert_eq!(
            command.render_command(json!({"a":"ready"})).unwrap(),
            "ready"
        );
        assert!(matches!(
            command.render_command(json!({"a":1})),
            Err(RenderError::Schema(_))
        ));

        let result = schema(&cache, SchemaBoundary::Success, b"success", &source);
        let view = CheckedTemplate::bind(
            &cache,
            template(RenderProfile::View, "{{ result.b }}"),
            &result,
        )
        .unwrap();
        let name = ResourceName::new("default").unwrap();
        let facts = ViewFacts {
            tool: &name,
            mode: &name,
            shown_windows: 0,
            omitted_windows: None,
        };
        assert_eq!(view.render_view(json!({"b":"ok"}), facts).unwrap(), "ok");
    }

    #[test]
    fn a_command_checks_the_whole_record_before_any_expansion() {
        let cache = SchemaCache::new();
        let params = schema(
            &cache,
            SchemaBoundary::Parameters,
            b"params",
            &json!({
                "type":"object", "additionalProperties":false, "required":["path"],
                "$defs":{"path":{"type":"string","minLength":1}},
                "properties":{"path":{"$ref":"#/$defs/path"}}
            }),
        );
        let command = CheckedTemplate::bind(
            &cache,
            template(RenderProfile::Command, "{{ params.path }}"),
            &params,
        )
        .unwrap();
        assert_eq!(
            command
                .render_command(json!({"path":"{{ literal }}"}))
                .unwrap(),
            "{{ literal }}"
        );
        let typo = CheckedTemplate::bind(
            &cache,
            template(RenderProfile::Command, "{{ params.typo }}"),
            &params,
        )
        .unwrap();
        for input in [
            json!({}),
            json!({"path":""}),
            json!({"path":false}),
            json!({"path":"PRIVATE","invocation":{}}),
            json!({"path":null}),
        ] {
            let RenderError::Schema(error) = typo.render_command(input).unwrap_err() else {
                panic!("an invalid command reached expansion");
            };
            assert_eq!(error.boundary, SchemaBoundary::Context);
            assert!(!format!("{error} {error:?}").contains("PRIVATE"));
        }
        assert!(matches!(
            typo.render_command(json!({"path":"valid"})),
            Err(RenderError::Expansion(_))
        ));
        let name = ResourceName::new("default").unwrap();
        let facts = ViewFacts {
            tool: &name,
            mode: &name,
            shown_windows: 0,
            omitted_windows: None,
        };
        assert!(matches!(
            command.render_view(Value::Null, facts),
            Err(RenderError::Profile { .. })
        ));
        assert!(matches!(
            CheckedTemplate::bind(&cache, template(RenderProfile::View, ""), &params),
            Err(RenderError::Profile { .. })
        ));
    }

    #[test]
    fn a_window_prefix_is_valid_only_for_presentation_and_keeps_item_constraints() {
        let cache = SchemaCache::new();
        let success = schema(
            &cache,
            SchemaBoundary::Success,
            b"windows",
            &json!({
                "type":"object", "additionalProperties":false, "required":["windows"],
                "properties":{"windows":{"$ref":"#/$defs/records"}},
                "$defs":{"records":{
                    "type":"array", "items":{"type":"integer", "minimum":1},
                    "minItems":2, "maxItems":2, "enum":[[1,2]]
                }},
                "const":{"windows":[1,2]}
            }),
        );
        let view = CheckedTemplate::bind(
            &cache,
            template(RenderProfile::View, "{{ result.windows | json }}"),
            &success,
        )
        .unwrap();
        let facts = ViewFacts {
            tool: &ResourceName::new("read").unwrap(),
            mode: &ResourceName::new("matches").unwrap(),
            shown_windows: 1,
            omitted_windows: Some(1),
        };
        let short = json!({"windows":[1]});
        assert_eq!(
            view.input().inlined()["properties"]["windows"]["minItems"],
            2
        );
        assert!(view.input().validate(&short).is_err());
        assert!(matches!(
            view.render_view(short.clone(), facts),
            Err(RenderError::Schema(_))
        ));
        assert_eq!(view.render_projection(short, facts).unwrap(), "[1]");
        for invalid in [json!([0]), json!([1, 2, 3]), json!(["1"])] {
            assert!(matches!(
                view.render_projection(json!({"windows":invalid}), facts),
                Err(RenderError::Schema(_))
            ));
        }
    }

    #[test]
    fn a_tool_cannot_replace_the_hosts_invocation_or_presentation_records() {
        let cache = SchemaCache::new();
        let success = schema(
            &cache,
            SchemaBoundary::Success,
            b"output",
            &json!({
                "type":"object", "additionalProperties":false,
                "required":["invocation","presentation"],
                "properties":{
                    "invocation":{"type":"string"},
                    "presentation":{"type":"integer"}
                }
            }),
        );
        let text = "{{ invocation.tool }}.{{ invocation.mode }} \
                    {{ presentation.shown_windows }} + {{ presentation.omitted_windows | json }}: \
                    {{ result.invocation }} {{ result.presentation }}";
        let view =
            CheckedTemplate::bind(&cache, template(RenderProfile::View, text), &success).unwrap();
        let facts = ViewFacts {
            tool: &ResourceName::new("read").unwrap(),
            mode: &ResourceName::new("matches").unwrap(),
            shown_windows: 2,
            omitted_windows: None,
        };
        let result = json!({"invocation":"write", "presentation":99});
        assert_eq!(
            view.render_view(result.clone(), facts).unwrap(),
            "read.matches 2 + null: write 99"
        );
        assert!(matches!(
            view.render_view(json!({"invocation":"write"}), facts),
            Err(RenderError::Schema(_))
        ));
        assert!(matches!(
            view.render_command(result.clone()),
            Err(RenderError::Profile { .. })
        ));
        assert!(matches!(
            CheckedTemplate::bind(&cache, template(RenderProfile::Command, ""), &success),
            Err(RenderError::Profile { .. })
        ));
        // Even an internally malformed host record fails before expansion.
        for (invocation, presentation) in [
            (
                json!({"tool":"read"}),
                json!({"shown_windows":2,"omitted_windows":1}),
            ),
            (
                json!({"tool":"read","mode":"matches","status":"ok"}),
                json!({"shown_windows":2,"omitted_windows":1}),
            ),
            (
                json!({"tool":"read","mode":"matches"}),
                json!({"shown_windows":-1,"omitted_windows":1}),
            ),
        ] {
            assert!(matches!(
                view.render(Map::from_iter([
                    ("result".into(), result.clone()),
                    ("invocation".into(), invocation),
                    ("presentation".into(), presentation),
                ])),
                Err(RenderError::Schema(_))
            ));
        }
    }

    #[test]
    fn the_view_revision_binds_the_source_and_its_result_contract() {
        let cache = SchemaCache::new();
        let bind = |source: &str, revision: &[u8], kind: &str| {
            let success = schema(
                &cache,
                SchemaBoundary::Success,
                revision,
                &json!({"type":kind}),
            );
            CheckedTemplate::bind(&cache, template(RenderProfile::View, source), &success).unwrap()
        };
        let view = bind("{{ result }}", b"a", "string");
        assert_eq!(view.input().label().to_string(), "@workspace//demo:payload");
        assert_eq!(view.input().revision(), Blake3Digest::of(b"a"));
        assert_eq!(view.input().boundary(), SchemaBoundary::Success);
        assert_eq!(view.input().canonical()["type"], "string");
        assert_eq!(
            view.revision(),
            bind("{{ result }}", b"a", "string").revision()
        );
        for other in [
            bind("{{ result }}\n", b"a", "string"),
            bind("{{ result }}", b"b", "string"),
            bind("{{ result }}", b"a", "integer"),
        ] {
            assert_ne!(view.revision(), other.revision());
        }
        let facts = ViewFacts {
            tool: &ResourceName::new("report").unwrap(),
            mode: &ResourceName::new("default").unwrap(),
            shown_windows: 0,
            omitted_windows: Some(0),
        };
        assert_eq!(
            view.render_view(json!("{{ private }}\n"), facts).unwrap(),
            "{{ private }}\n"
        );
    }
}
