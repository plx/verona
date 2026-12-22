//! Provider registration and model names (#759), adapter identities and
//! binding namespaces (#785), reasoning item and file ids (#1007), request
//! ids (#781).
//!
//! # Rules
//!
//! All these ids stay bare strings in recorded requests. A [`ProviderId`]
//! selects a registration, a [`ModelId`] selects one of its models, and an
//! [`AdapterId`] identifies the adapter that lowered a request. Only a
//! [`BindingNamespace`] identifies a reader of provider-native content.
//! The built-in clients use the same spelling for all three provider names.
//!
//! Providers choose the text of [`ReasoningItemId`] and [`ProviderFileId`].
//! Preserve every string exactly and leave input checks to the adapter.
//! The ids remain distinct even when their text matches.
//!
//! ```
//! use verona_types::{ProviderFileId, ReasoningItemId};
//!
//! let item = ReasoningItemId::new("xyz");
//! let file = ProviderFileId::new("xyz");
//! let _: (ReasoningItemId, ProviderFileId) = (item, file);
//! ```
//!
//! ```compile_fail,E0308
//! use verona_types::{ProviderFileId, ReasoningItemId};
//!
//! let item = ReasoningItemId::new("xyz");
//! let file = ProviderFileId::new("xyz");
//! let _: (ReasoningItemId, ProviderFileId) = (file, item);
//! ```
//!
//! A [`ProviderRequestId`] keeps the provider's text exactly, as a bare
//! string in the journal and for clients. It never holds a digest of an id:
//! code that must hide the id stores a [`Blake3Digest`](crate::Blake3Digest).
//! A response id is another value, and so are the request ids of JSON-RPC, MCP
//! and LSP.

use std::sync::LazyLock;

crate::string_id! {
    /// A provider's registration key: the name a provider is registered and
    /// configured under, such as `anthropic` or `openai`.
    ///
    /// The model catalog, the credentials configuration and role preferences
    /// all key on it. It is not an adapter id (`AdapterInfo.id`), which for
    /// the Bedrock, Vertex, Azure and compatible transports differs from the
    /// key the adapter is registered under. It is not a binding namespace,
    /// which names the provider that can read provider-bound content, and it
    /// is not a quota scope, which groups requests for rate limits, such as
    /// `anthropic/count_tokens`.
    pub struct ProviderId(String);
}

impl ProviderId {
    /// Registration key of the built-in Anthropic client.
    pub const ANTHROPIC: &str = "anthropic";
    /// Registration key of the built-in OpenAI client.
    pub const OPENAI: &str = "openai";
    /// Registration key of the built-in Gemini client.
    pub const GOOGLE: &str = "google";
}

crate::string_id! {
    /// The adapter instance that lowered a request, recorded in
    /// `InvocationInput` (spec 13.1). Its [`ProviderId`] can differ.
    /// An adapter may speak several wire formats, and its name alone
    /// does not grant access to provider-bound content.
    pub struct AdapterId(String);
}

crate::string_id! {
    /// The name a decoder stamps on native content, or a lowerer reads
    /// request extras under. A namespace can span multiple adapters.
    /// For example, Bedrock and Vertex share the Anthropic namespace for
    /// Claude content despite their distinct [`AdapterId`]s and registrations.
    pub struct BindingNamespace(String);
}

impl BindingNamespace {
    /// Use an adapter's own name when each deployment has its own namespace.
    /// This binds Responses content to one deployment and names request
    /// extras for every dialect except Messages.
    #[must_use]
    pub fn for_adapter(adapter: &AdapterId) -> Self {
        Self::new(adapter.as_str())
    }
}

/// The built-in Anthropic adapter.
pub static ANTHROPIC_ADAPTER: LazyLock<AdapterId> =
    LazyLock::new(|| AdapterId::new(ProviderId::ANTHROPIC));
/// The built-in OpenAI adapter.
pub static OPENAI_ADAPTER: LazyLock<AdapterId> =
    LazyLock::new(|| AdapterId::new(ProviderId::OPENAI));
/// The Gemini Developer API adapter.
pub static GOOGLE_ADAPTER: LazyLock<AdapterId> =
    LazyLock::new(|| AdapterId::new(ProviderId::GOOGLE));

/// Messages content and extras, including Claude on Bedrock and Vertex.
pub static ANTHROPIC_NAMESPACE: LazyLock<BindingNamespace> =
    LazyLock::new(|| BindingNamespace::new(ProviderId::ANTHROPIC));
/// Content and extras specific to the built-in OpenAI adapter.
pub static OPENAI_NAMESPACE: LazyLock<BindingNamespace> =
    LazyLock::new(|| BindingNamespace::for_adapter(&OPENAI_ADAPTER));
/// Content from the Gemini decoder, including Gemini on Vertex.
pub static GOOGLE_NAMESPACE: LazyLock<BindingNamespace> =
    LazyLock::new(|| BindingNamespace::new(ProviderId::GOOGLE));

crate::string_id! {
    /// A model id as the provider's API names it, such as `claude-opus-5-5`
    /// or `gpt-6.2-sol`.
    ///
    /// A model id is unique only within its provider, so code that looks a
    /// model up takes a [`ProviderId`] as well.
    pub struct ModelId(String);
}

crate::string_id! {
    /// A provider's opaque id for one returned reasoning item.
    pub struct ReasoningItemId(String);
}

crate::string_id! {
    /// A file in a provider's store, referenced by media and citations.
    pub struct ProviderFileId(String);
}

crate::string_id! {
    /// The id a provider gave one HTTP request or WebSocket upgrade, such as
    /// `req_1`. The provider's support team can look the request up by it.
    ///
    /// It can be traced to an account, so never log it in clear.
    pub struct ProviderRequestId(String);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{AdapterId, BindingNamespace, ModelId, ProviderId};

    #[test]
    fn adapter_and_namespace_preserve_the_recorded_spelling() {
        let old = r#"["bedrock","anthropic","azure.r.d","azure.r.d"]"#;
        let names: (AdapterId, BindingNamespace, AdapterId, BindingNamespace) =
            serde_json::from_str(old).unwrap();
        assert_eq!(names.1, *super::ANTHROPIC_NAMESPACE);
        assert_eq!(names.3, BindingNamespace::for_adapter(&names.2));
        assert_eq!(serde_json::to_string(&names).unwrap(), old);
    }

    #[test]
    fn the_ids_keep_the_bare_string_form() {
        let provider = ProviderId::new("anthropic");
        let model = ModelId::new("claude-opus-5-5");
        assert_eq!(
            serde_json::to_string(&(&provider, &model)).unwrap(),
            r#"["anthropic","claude-opus-5-5"]"#
        );
        let back: (ProviderId, ModelId) =
            serde_json::from_str(r#"["anthropic","claude-opus-5-5"]"#).unwrap();
        assert_eq!(back, (provider, model));
    }

    #[test]
    fn a_map_keyed_by_an_id_is_found_by_str() {
        let models = BTreeMap::from([(ModelId::new("claude-opus-5-5"), 1)]);
        assert_eq!(models.get("claude-opus-5-5"), Some(&1));
        let providers = BTreeMap::from([(ProviderId::new("openai"), 2)]);
        assert_eq!(providers.get("openai"), Some(&2));
    }
}
