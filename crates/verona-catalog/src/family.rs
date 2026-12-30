//! Model-family keys shared by prompt and tool definitions (#173).

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use verona_types::ModelIdParts;

/// A model family used to select prompt and tool variants.
///
/// A family name is non-empty and uses only lowercase ASCII letters, digits,
/// `-`, and `_`, so it is always a single segment of a template id. Examples
/// are `claude` and `gpt`. A family with no variants of its own renders the
/// default templates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct ModelFamily(String);

impl ModelFamily {
    /// Creates a family from its name.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidModelFamily`] if the name is empty or has a character
    /// other than a lowercase ASCII letter, a digit, `-`, or `_`.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidModelFamily> {
        let name = name.into();
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
        if valid {
            Ok(Self(name))
        } else {
            Err(InvalidModelFamily(name))
        }
    }

    /// Resolve a model ID by the first hyphen-delimited component of its
    /// name, after any routing or platform prefix ([`ModelIdParts::name`]),
    /// so `openai/gpt-5` is `gpt` and `us.anthropic.claude-sonnet-4-6` is
    /// `claude`. `ChatGPT` and the numbered OpenAI reasoning models share
    /// GPT's tool conventions. An invalid component uses the default.
    #[must_use]
    pub fn for_model_id(id: &str) -> Option<Self> {
        let name = ModelIdParts::parse(id).name();
        let stem = name.split('-').next()?;
        let reasoning = stem
            .strip_prefix('o')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()));
        Self::new(if stem == "chatgpt" || reasoning {
            "gpt"
        } else {
            stem
        })
        .ok()
    }

    /// Select the longest registered family that matches the model ID's name
    /// ([`ModelIdParts::name`]) up to a hyphen or its end, then try the
    /// catalog family for aliases such as the OpenAI reasoning models.
    #[must_use]
    pub fn select<'a, T>(
        families: &'a std::collections::BTreeMap<Self, T>,
        model: &str,
    ) -> Option<(&'a Self, &'a T)> {
        let name = ModelIdParts::parse(model).name();
        families
            .iter()
            .filter(|(family, _)| {
                name.strip_prefix(family.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
            })
            .max_by_key(|(family, _)| family.as_str().len())
            .or_else(|| families.get_key_value(&Self::for_model_id(model)?))
    }

    /// The family's name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ModelFamily {
    type Err = InvalidModelFamily;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl From<ModelFamily> for String {
    fn from(family: ModelFamily) -> Self {
        family.0
    }
}

impl TryFrom<String> for ModelFamily {
    type Error = InvalidModelFamily;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

/// A string that is not a valid [`ModelFamily`] name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid model family {0:?}: expected lowercase ASCII letters, digits, `-`, or `_`, and at least one character"
)]
pub struct InvalidModelFamily(String);

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn native_reasoning_ids_share_gpt_conventions_and_invalid_families_fall_back() {
        for id in ["o1", "openai/o3-mini", "o4-mini", "chatgpt-example"] {
            assert_eq!(ModelFamily::for_model_id(id).unwrap().as_str(), "gpt");
        }
        for id in ["", "provider/", "-missing", "not a family"] {
            assert!(ModelFamily::for_model_id(id).is_none());
        }
        assert_eq!(
            ModelFamily::for_model_id("other-model").unwrap().as_str(),
            "other"
        );
    }

    #[test]
    fn bedrock_platform_prefixes_are_skipped() {
        for id in [
            "us.anthropic.claude-sonnet-4-6",
            "global.anthropic.claude-haiku-4-5-20251001-v1:0",
            "anthropic.claude-opus-4-6-v1",
        ] {
            assert_eq!(ModelFamily::for_model_id(id).unwrap().as_str(), "claude");
        }
        let families: std::collections::BTreeMap<_, _> = [("claude", 1), ("claude-opus", 2)]
            .map(|(name, style)| (ModelFamily::new(name).unwrap(), style))
            .into();
        let select = |id| ModelFamily::select(&families, id).map(|(_, style)| *style);
        assert_eq!(select("us.anthropic.claude-sonnet-4-6"), Some(1));
        assert_eq!(select("eu.anthropic.claude-opus-4-6-v1"), Some(2));
        assert_eq!(select("anthropic/claude-opus-4.6"), Some(2));
        assert_eq!(select("gpt-5"), None);
    }

    #[test]
    fn snapshot_models_keep_their_family_behind_any_prefix() {
        let catalog = crate::snapshot::bundled().unwrap();
        for model in catalog.models() {
            let id = model.id.as_str();
            let family = ModelFamily::for_model_id(id);
            assert!(family.is_some(), "{id}");
            let routed = format!("{}/{id}", model.provider.as_str());
            assert_eq!(ModelFamily::for_model_id(&routed), family, "{routed}");
            let profile = format!("us.{}.{id}", model.provider.as_str());
            assert_eq!(ModelFamily::for_model_id(&profile), family, "{profile}");
        }
    }

    proptest! {
        #[test]
        fn qualification_and_model_versions_keep_the_same_family(
            provider in "[a-z]{1,12}", family in "[a-z]{1,10}", version in "[0-9]{1,4}"
        ) {
            let bare = format!("{family}-{version}");
            prop_assert_eq!(ModelFamily::for_model_id(&bare), ModelFamily::for_model_id(&format!("{provider}/{bare}")));
        }
    }
}
