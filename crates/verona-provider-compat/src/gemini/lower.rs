//! Lower one frozen Gemini request without retaining a remote conversation (#158).

mod content;

use serde_json::{Value, json};
use verona_catalog::model::MediaInputs;
use verona_provider::{
    adapter::{AdapterInfo, Change, LoweredRequest, SourceMap, Transformation},
    error::LowerError,
    request::{
        CanonicalRequest, ReasoningControls, ReasoningSummary, RequestSourceRef, ToolChoice,
        ToolSpec,
    },
};
use verona_types::GOOGLE_NAMESPACE;
use verona_types::{BilledTokens, ReasoningEffort};

fn unsupported(what: &'static str) -> LowerError {
    LowerError::Unsupported {
        what: what.to_owned(),
    }
}

/// Narrows a token count to the 32-bit signed integer that the Gemini API
/// declares for `field`. A count that does not fit is refused, never truncated
/// (#969).
fn narrow(field: &'static str, tokens: BilledTokens) -> Result<i32, LowerError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the conversion error says only that the count does not fit, which this error says with the count and the field"
    )]
    i32::try_from(tokens.get()).map_err(|_| LowerError::Unsupported {
        what: format!(
            "{field} of {tokens} tokens, above the API's limit of {}",
            i32::MAX
        ),
    })
}

pub(super) fn reasoning_supported(model: &str) -> bool {
    model.starts_with("gemini-") || model.starts_with("gemma-4")
}

fn thinking(model: &str, controls: &ReasoningControls) -> Result<Value, LowerError> {
    if !reasoning_supported(model) {
        return Err(unsupported("Gemini thinking controls for this model"));
    }
    let mut config = json!({});
    if let Some(summary) = controls.summary {
        config["includeThoughts"] = match summary {
            ReasoningSummary::Auto => Value::Bool(true),
            ReasoningSummary::Omitted => Value::Bool(false),
            _ => return Err(unsupported("Gemini thought summary length")),
        };
    }
    if let Some(budget) = controls.budget_tokens {
        if controls.effort.is_some() || !model.starts_with("gemini-2.5-") {
            return Err(unsupported(
                "Gemini thinking budget requires a 2.5 model without a level",
            ));
        }
        config["thinkingBudget"] = narrow("thinkingBudget", budget)?.into();
    }
    if let Some(level) = controls.effort {
        if model.starts_with("gemini-2.5-") {
            return Err(unsupported("Gemini 2.5 accepts a thinking budget only"));
        }
        config["thinkingLevel"] = match level {
            ReasoningEffort::Minimal if !model.starts_with("gemini-4-") => "minimal",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::Xhigh if matches!(model, "gemini-4-neon" | "gemini-4-hydrogen") => {
                "xhigh"
            }
            _ => return Err(unsupported("Gemini thinking level")),
        }
        .into();
    }
    Ok(config)
}

fn generation(request: &CanonicalRequest) -> Result<Value, LowerError> {
    let mut options = json!({});
    if let Some(max) = request.output.max_output_tokens {
        if max == BilledTokens::ZERO {
            return Err(unsupported("zero Gemini output token limit"));
        }
        options["maxOutputTokens"] = narrow("maxOutputTokens", max)?.into();
    }
    if !request.output.stop_sequences.is_empty() {
        options["stopSequences"] = json!(request.output.stop_sequences);
    }
    if let Some(controls) = &request.reasoning {
        options["thinkingConfig"] = thinking(request.model.as_str(), controls)?;
    }
    if let Some(schema) = &request.output_schema {
        options["responseMimeType"] = "application/json".into();
        options["responseJsonSchema"] = schema.clone();
    }
    Ok(options)
}

#[derive(Default)]
struct Evidence {
    map: SourceMap,
    changes: Vec<Transformation>,
}

impl Evidence {
    fn note(&mut self, source: &RequestSourceRef, block: Option<usize>, change: Change) {
        self.changes.push(Transformation {
            source: source.clone(),
            block,
            change,
        });
    }

    fn cache(&mut self, source: &RequestSourceRef, marked: bool) {
        if marked {
            self.note(
                source,
                None,
                Change::CacheBreakpointDropped {
                    reason: "Gemini does not support per-block cache breakpoints".into(),
                },
            );
        }
    }
}

fn tools(
    request: &CanonicalRequest,
    body: &mut Value,
    evidence: &mut Evidence,
) -> Result<(), LowerError> {
    if request.preamble.tools.is_empty() {
        if matches!(request.tool_choice, ToolChoice::Required) {
            return Err(unsupported(
                "Gemini requires at least one declared function",
            ));
        }
        return Ok(());
    }
    if request.parallel_tool_calls == Some(false) && request.tool_choice != ToolChoice::None {
        return Err(unsupported("Gemini cannot enforce single-call turns"));
    }
    let mut declarations = Vec::new();
    for tool in &request.preamble.tools {
        let ToolSpec::Function {
            name,
            description,
            input_schema,
        } = &tool.spec
        else {
            return Err(unsupported("native tool in Gemini function declarations"));
        };
        if !super::valid_function(name) || !input_schema.is_object() {
            return Err(unsupported("invalid Gemini function declaration"));
        }
        evidence.cache(&tool.source, tool.cache_breakpoint.is_some());
        evidence.map.push(
            format!("/tools/0/functionDeclarations/{}", declarations.len()),
            tool.source.clone(),
            None,
        );
        declarations.push(
            json!({"name":name,"description":description,"parametersJsonSchema":input_schema}),
        );
    }
    body["tools"] = json!([{"functionDeclarations":declarations}]);
    body["toolConfig"]["functionCallingConfig"] = match &request.tool_choice {
        ToolChoice::Auto => json!({"mode":"AUTO"}),
        ToolChoice::None => json!({"mode":"NONE"}),
        ToolChoice::Required => json!({"mode":"ANY"}),
        ToolChoice::Tool { name } => json!({"mode":"ANY","allowedFunctionNames":[name]}),
    };
    Ok(())
}

pub(super) fn lower(
    adapter: AdapterInfo,
    request: &CanonicalRequest,
    media: Option<MediaInputs>,
) -> Result<LoweredRequest, LowerError> {
    request.validate()?;
    if !super::valid_model(request.model.as_str()) {
        return Err(unsupported("invalid Gemini model ID"));
    }
    if request
        .extras
        .get(&*GOOGLE_NAMESPACE)
        .is_some_and(|fields| !fields.is_empty())
    {
        return Err(unsupported("extra Gemini request fields"));
    }
    let mut evidence = Evidence::default();
    let mut body = json!({});
    let mut system = Vec::new();
    for instruction in &request.preamble.system {
        evidence.cache(&instruction.source, instruction.cache_breakpoint.is_some());
        evidence.map.push(
            format!("/systemInstruction/parts/{}", system.len()),
            instruction.source.clone(),
            None,
        );
        system.push(json!({"text":instruction.text}));
    }
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts":system});
    }
    tools(request, &mut body, &mut evidence)?;
    body["contents"] = content::contents(request, &mut evidence, media)?;
    let options = generation(request)?;
    if options != json!({}) {
        body["generationConfig"] = options;
    }
    evidence.map.record_tool_loads(request);
    let bytes = serde_json::to_vec(&body).map_err(|e| LowerError::Encode {
        message: e.to_string(),
    })?;
    let mut result = LoweredRequest::new(adapter, request.model.clone(), bytes, evidence.map);
    result.transformations = evidence.changes;
    Ok(result)
}
