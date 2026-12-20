//! Positive list of metadata read from frozen objects (#263, #631). Unknown fields,
//! including tool arguments, messages, model blocks and credentials, are skipped.

use opentelemetry::{KeyValue, trace::TraceContextExt};
use serde::{Deserialize, de::DeserializeOwned};
use verona_model::id::ObjectRef;
use verona_provider::event::Usage;
use verona_types::{ModelId, ProviderId};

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
    usage: Usage,
}

fn read<T: DeserializeOwned>(
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    key: ObjectRef,
) -> Option<T> {
    serde_json::from_slice(&get(key)?).ok()
}

/// The invocation's model id and the registration key of its provider. Each
/// is `unknown` when the frozen objects do not name it.
pub(super) fn model(
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    config: ObjectRef,
) -> (ModelId, ProviderId) {
    let Some(config) = read::<Config>(get, config) else {
        return ("unknown".into(), "unknown".into());
    };
    let provider = config
        .role_resolution_ref
        .and_then(|key| read::<Resolution>(get, key))
        .map_or_else(|| "unknown".into(), |resolution| resolution.provider);
    (config.model, provider)
}

pub(super) fn tool(
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    request: ObjectRef,
) -> Option<String> {
    read::<Call>(get, request).map(|call| call.name)
}

pub(super) fn counts(
    call: &super::Pending<crate::span::InvocationFields>,
    get: &impl Fn(ObjectRef) -> Option<Vec<u8>>,
    output: ObjectRef,
) {
    let Some(Output { usage }) = read(get, output) else {
        return;
    };
    let input = usage.input_tokens.map(|_| usage.total_input_tokens());
    if let Some(fields) = &call.fields {
        if let Some(input) = input {
            fields.input_tokens.record(&input);
        }
        if let Some(output) = usage.output_tokens {
            fields.output_tokens.record(&output);
        }
    }
    let Some(span) = &call.active.remote else {
        return;
    };
    for (key, value) in [
        ("gen_ai.usage.input_tokens", input),
        ("gen_ai.usage.output_tokens", usage.output_tokens),
        (
            "gen_ai.usage.cache_read.input_tokens",
            usage.cache_read_tokens,
        ),
        (
            "gen_ai.usage.cache_write.input_tokens",
            usage.cache_write_tokens,
        ),
    ] {
        if let Some(value) = value.and_then(|n| i64::try_from(n.get()).ok()) {
            span.span().set_attribute(KeyValue::new(key, value));
        }
    }
}
