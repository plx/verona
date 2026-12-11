//! Model-family keys shared by prompt and tool definitions (#173).

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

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

    /// Resolve a provider-qualified catalog ID by its first hyphen-delimited
    /// model component. `ChatGPT` and the numbered OpenAI reasoning models
    /// share GPT's tool conventions. An invalid component uses the default.
    #[must_use]
    pub fn for_model_id(id: &str) -> Option<Self> {
        let name = id.rsplit('/').next()?;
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

    /// Select the longest registered family matching a model component, then try
    /// the catalog family for aliases such as the OpenAI reasoning models.
    #[must_use]
    pub fn select<'a, T>(
        families: &'a std::collections::BTreeMap<Self, T>,
        model: &str,
    ) -> Option<(&'a Self, &'a T)> {
        let name = model.rsplit('/').next()?;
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
