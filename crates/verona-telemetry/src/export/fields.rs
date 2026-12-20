//! Positive list of metadata read from frozen objects (#263, #631, #1073). Unknown fields,
//! including tool arguments, messages, model blocks and credentials, are skipped.

use std::collections::BTreeSet;

use serde::{Deserialize, de::DeserializeOwned};
use verona_log::ModelLabels;
use verona_model::id::ObjectRef;
use verona_provider::event::Usage;
use verona_types::{BilledTokens, ModelId, ProviderId};

use crate::span::OperationName;

#[derive(Deserialize)]
struct Config {
    model: ModelId,
    role_resolution_ref: Option<ObjectRef>,
}

#[derive(Deserialize)]
struct Resolution {
    provider: ProviderId,
}

#[derive(Deserialize)]
struct Call {
    name: String,
}

#[derive(Deserialize)]
struct Output {
    usage: Counts,
}

// Provider usage can also include free text and arbitrary server tool names.
#[derive(Deserialize)]
struct Counts {
    #[serde(rename = "input_tokens")]
    input: Option<BilledTokens>,
    #[serde(rename = "output_tokens")]
    output: Option<BilledTokens>,
    #[serde(rename = "cache_read_tokens")]
    cache_read: Option<BilledTokens>,
    #[serde(rename = "cache_write_tokens")]
    cache_write: Option<BilledTokens>,
}

impl From<Counts> for Usage {
    fn from(counts: Counts) -> Self {
        Self {
            input_tokens: counts.input,
            output_tokens: counts.output,
            cache_read_tokens: counts.cache_read,
            cache_write_tokens: counts.cache_write,
            ..Self::default()
        }
    }
}

fn read<T: DeserializeOwned>(
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    key: ObjectRef,
) -> Option<T> {
    // Projection is best effort after the journal append. Skip unreadable metadata.
    serde_json::from_slice(&get(key)?).ok()
}

/// Resolve the pair before either sink sees it. A missing provider hides both names.
pub(super) fn model(get: &impl Fn(ObjectRef) -> Option<Vec<u8>>, config: ObjectRef) -> ModelLabels {
    let Some(config) = read::<Config>(get, config) else {
        return ModelLabels::UNKNOWN;
    };
    config
        .role_resolution_ref
        .and_then(|key| read::<Resolution>(get, key))
        .map_or(ModelLabels::UNKNOWN, |resolution| {
            ModelLabels::new(&resolution.provider, &config.model)
        })
}

pub(super) fn tool(
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    request: ObjectRef,
    tools: &BTreeSet<String>,
) -> Option<OperationName> {
    OperationName::registered(&read::<Call>(get, request)?.name, tools)
}

pub(super) fn counts(
    call: &super::Pending<crate::span::InvocationFields>,
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    output: ObjectRef,
) {
    let Some(Output { usage }) = read(get, output) else {
        return;
    };
    let usage = Usage::from(usage);
    let input = usage.input_tokens.map(|_| usage.total_input_tokens());
    if let Some(fields) = &call.fields {
        if let Some(input) = input {
            fields.input_tokens.record(&input);
        }
        if let Some(output) = usage.output_tokens {
            fields.output_tokens.record(&output);
        }
    }
    if let Some(span) = &call.active.remote {
        super::remote::counts(
            span,
            input,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        );
    }
}
