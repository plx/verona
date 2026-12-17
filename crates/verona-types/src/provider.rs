//! The names that pick a provider and a model: [`ProviderId`] and
//! [`ModelId`].
//!
//! Owned by #759: Move `ProviderId`, `ModelId` and `RoleId` into `verona-types`
//! and delete the duplicates.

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

crate::string_id! {
    /// A model id as the provider's API names it, such as `claude-opus-5-5`
    /// or `gpt-6.2-sol`.
    ///
    /// A model id is unique only within its provider, so code that looks a
    /// model up takes a [`ProviderId`] as well.
    pub struct ModelId(String);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{ModelId, ProviderId};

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
