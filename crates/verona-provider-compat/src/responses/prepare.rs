//! Freeze the wire message and account for every replaced input (#586).

use std::{collections::BTreeSet, sync::Arc};

use serde_json::{Map, Value, json};
use verona_provider::{
    adapter::{Change, LoweredRequest, SourceMap, Transformation},
    error::LowerError,
    request::{CanonicalRequest, Preamble, Provenance, RequestItem},
};

use super::unsupported;

pub(super) enum Material {
    Previous(String),
    Window(Arc<[Value]>),
}

// This is ephemeral. No opaque window or response ID enters a journal item.
pub(super) struct Prefix {
    pub preamble: Preamble,
    pub items: Vec<RequestItem>,
    pub material: Material,
}

impl Prefix {
    pub(super) fn new(request: &CanonicalRequest, material: Material) -> Self {
        Self {
            preamble: request.preamble.clone(),
            items: request.items.clone(),
            material,
        }
    }

    fn matches(&self, request: &CanonicalRequest) -> bool {
        self.preamble == request.preamble
            && request.items.starts_with(&self.items)
            && self
                .items
                .iter()
                .all(|item| item.provenance == Provenance::Original)
    }
}

fn body(request: &LoweredRequest) -> Result<Map<String, Value>, LowerError> {
    serde_json::from_slice(&request.body).map_err(|err| encode(&err))
}

fn encode(err: &serde_json::Error) -> LowerError {
    LowerError::Encode {
        message: err.to_string(),
    }
}

pub(super) fn websocket(
    mut lowered: LoweredRequest,
    request: &CanonicalRequest,
    prefix: Option<&Prefix>,
) -> Result<LoweredRequest, LowerError> {
    let mut wire = body(&lowered)?;
    wire.remove("stream");
    wire.insert("type".into(), json!("response.create"));
    if let Some(prefix) = prefix.filter(|p| p.matches(request)) {
        replace_prefix(&mut wire, &mut lowered, request, prefix)?;
    }
    lowered.body = serde_json::to_vec(&wire)
        .map_err(|err| encode(&err))?
        .into();
    Ok(lowered)
}

fn input_index(pointer: &str) -> Option<(usize, &str)> {
    let part = pointer.strip_prefix("/input/")?;
    let (number, tail) = part.split_at(part.find('/').unwrap_or(part.len()));
    Some((number.parse().ok()?, tail))
}

fn replace_prefix(
    wire: &mut Map<String, Value>,
    lowered: &mut LoweredRequest,
    request: &CanonicalRequest,
    prefix: &Prefix,
) -> Result<(), LowerError> {
    // A single canonical item can emit several wire items, or none.
    // Measure the cut in the fully validated request, never by slicing
    // a canonical tool call away from its result before validation.
    let suffix = request.items[prefix.items.len()..]
        .iter()
        .map(|item| &item.source)
        .collect::<BTreeSet<_>>();
    let input = wire
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| unsupported("invalid Responses input"))?;
    let cut = lowered
        .source_map
        .mappings()
        .iter()
        .filter(|m| suffix.contains(&m.source))
        .filter_map(|m| input_index(&m.pointer).map(|(index, _)| index))
        .min()
        .unwrap_or(input.len());
    let (pointer, reason, added) = match &prefix.material {
        // Never refer to a response without new wire input.
        Material::Previous(_) if cut == input.len() => return Ok(()),
        Material::Previous(id) => {
            input.drain(..cut);
            wire.insert("previous_response_id".into(), json!(id));
            (
                "/previous_response_id",
                "continued the active WebSocket response",
                0,
            )
        }
        Material::Window(window) => {
            input.splice(..cut, window.iter().cloned());
            (
                "/input",
                "replaced the original prefix with a compacted input window",
                window.len(),
            )
        }
    };
    let mut map = SourceMap::new();
    let mut replaced = BTreeSet::new();
    for mapping in lowered.source_map.mappings() {
        let source = &mapping.source;
        let location = match input_index(&mapping.pointer) {
            Some((index, _)) if index < cut => {
                if replaced.insert(source) {
                    map.push(pointer, source.clone(), None);
                    lowered.transformations.push(Transformation {
                        source: source.clone(),
                        block: None,
                        change: Change::Converted {
                            reason: reason.into(),
                        },
                    });
                }
                continue;
            }
            Some((index, tail)) => format!("/input/{}{tail}", index - cut + added),
            None => mapping.pointer.clone(),
        };
        map.push(location, source.clone(), mapping.block);
    }
    map.record_tool_loads(request);
    lowered.source_map = map;
    Ok(())
}

pub(super) fn compact(
    mut lowered: LoweredRequest,
    request: &CanonicalRequest,
) -> Result<LoweredRequest, LowerError> {
    let mut wire = body(&lowered)?;
    wire.retain(|key, _| {
        matches!(
            key.as_str(),
            "model" | "input" | "instructions" | "prompt_cache_key"
        )
    });
    let mut map = SourceMap::new();
    for mapping in lowered.source_map.mappings() {
        if mapping.pointer.starts_with("/tools/") {
            lowered.transformations.push(Transformation {
                source: mapping.source.clone(),
                block: mapping.block,
                change: Change::Omitted {
                    reason: "standalone compaction has no tool definitions".into(),
                },
            });
        } else {
            map.push(&mapping.pointer, mapping.source.clone(), mapping.block);
        }
    }
    map.record_tool_loads(request);
    lowered.source_map = map;
    lowered.body = serde_json::to_vec(&wire)
        .map_err(|err| encode(&err))?
        .into();
    Ok(lowered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::OpenResponsesClient;
    use proptest::prelude::*;
    use verona_content::item::{Item, Role};
    use verona_provider::adapter::ProviderAdapter;

    proptest! {
        #[test]
        fn replacement_keeps_the_entire_suffix_and_all_attribution(
            old in 1usize..8,
            fresh in 1usize..8,
            window in 0usize..6,
            text in ".{1,64}"
        ) {
            let client = OpenResponsesClient::new("lab","http://127.0.0.1:1").expect("client");
            let mut request=CanonicalRequest::new("model");
            for i in 0..old+fresh {
                request.items.push(RequestItem::new(format!("source-{i}"),Item::text(Role::User,format!("{text}:{i}"))));
            }
            let full=client.lower(&request).expect("full");
            let original=body(&full).expect("wire");
            let mut history=request.clone();
            history.items.truncate(old);
            let material=if window==0 {Material::Previous("response".into())} else {
                Material::Window((0..window).map(|i| json!({"type":"compaction","id":i})).collect())
            };
            let prefix=Prefix::new(&history,material);
            let lowered=websocket(full,&request,Some(&prefix)).expect("turn");
            prop_assert_eq!(lowered.unaccounted_sources(&request).len(),0);
            let data:Value=serde_json::from_slice(&lowered.body).expect("message");
            prop_assert_eq!(&data["input"].as_array().expect("new")[window..],
                &original["input"].as_array().expect("original")[old..]);
            for mapping in lowered.source_map.mappings() {
                prop_assert!(data.pointer(&mapping.pointer).is_some());
            }
            for i in 0..fresh {
                let source=&request.items[old+i].source;
                let at=format!("/input/{}",window+i);
                prop_assert_eq!(&lowered.source_map.resolve(&at).expect("mapped").source,source);
            }
            request.items[old-1].provenance=Provenance::Copy;
            let changed=websocket(client.lower(&request).unwrap(),&request,Some(&prefix)).unwrap();
            let data=body(&changed).unwrap();
            prop_assert!(!data.contains_key("previous_response_id"));
            prop_assert_eq!(&data["input"],&original["input"]);
        }
    }
}
