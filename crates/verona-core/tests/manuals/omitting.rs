//! A provider that always skips the first placement of one manual (#1586).

use std::sync::{Arc, OnceLock};
use verona_content::{block::ContentBlock, item::Item};
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Change, Credentials, LoweredRequest, ProviderAdapter,
        ProviderStream, Transformation, WireDialect,
    },
    error::LowerError,
    request::{CanonicalRequest, RequestSourceRef},
};
use verona_testkit::scripted::ScriptedProvider;
use verona_types::{ByteSize, ModelId};

/// The first placement never reaches the model. Reusing just its path
/// capability or its source pointer would hide the guidance indefinitely.
#[derive(Debug, Clone)]
pub(crate) struct Omitting {
    inner: ScriptedProvider,
    target: Item,
    pub(crate) truncate: bool,
    omit: Arc<OnceLock<RequestSourceRef>>,
}

impl Omitting {
    pub(crate) fn new(inner: ScriptedProvider, target: Item) -> Self {
        Self {
            inner,
            target,
            truncate: false,
            omit: Arc::default(),
        }
    }
}

impl ProviderAdapter for Omitting {
    fn info(&self) -> AdapterInfo {
        self.inner.info()
    }
    fn capabilities(&self, model: &ModelId) -> Capabilities {
        self.inner.capabilities(model)
    }
    fn dialect(&self, model: &ModelId) -> WireDialect {
        self.inner.dialect(model)
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        if let Some(first) = request.items.iter().find(|item| item.item == self.target) {
            self.omit.get_or_init(|| first.source.clone());
        }
        let Some(position) = request
            .items
            .iter()
            .position(|item| self.omit.get() == Some(&item.source))
        else {
            return self.inner.lower(request);
        };
        let mut sent = request.clone();
        let change = if self.truncate {
            let [ContentBlock::Text(block)] = sent.items[position].item.content.as_mut_slice()
            else {
                panic!("the fixture expects a single manual text block");
            };
            let original_bytes = ByteSize::from_len(block.text.len()).get();
            block.text.truncate("Capability".len());
            Change::Truncated {
                original_bytes,
                kept_bytes: ByteSize::from_len(block.text.len()).get(),
                reason: "fixture sent only a prefix".into(),
            }
        } else {
            sent.items.remove(position);
            Change::Omitted {
                reason: "fixture skipped the earlier placement".into(),
            }
        };
        let mut lowered = self.inner.lower(&sent)?;
        lowered.transformations.push(Transformation {
            source: request.items[position].source.clone(),
            block: Some(0),
            change,
        });
        Ok(lowered)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ProviderStream {
        self.inner.stream(request, credentials, cancel)
    }
}
