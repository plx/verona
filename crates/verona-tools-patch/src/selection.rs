//! Select the editing interface for the model serving an invocation (#202).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use verona_catalog::family::ModelFamily;
use verona_types::BuiltinTool;

/// An editing interface that can be sent to a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditStyle {
    /// Use contextual Codex-format patches.
    Patch,
    /// Use the exact-replace and multi-edit tools.
    ExactReplace,
}

impl EditStyle {
    /// Whether this tool belongs in the selected interface.
    #[must_use]
    pub fn offers(self, name: &str) -> bool {
        match BuiltinTool::from_name(name) {
            Some(BuiltinTool::Edit | BuiltinTool::MultiEdit) => self == Self::ExactReplace,
            Some(BuiltinTool::ApplyPatch) => self == Self::Patch,
            _ => true,
        }
    }
}

/// Snapshot of configuration overrides for the catalog's default edit style.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditPolicy {
    /// Override the default for models without a matching family override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<EditStyle>,
    /// Per-family overrides. The longest registered family match wins.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub families: BTreeMap<ModelFamily, EditStyle>,
}

impl EditPolicy {
    /// Select for the catalog ID resolved for this invocation, including aliases.
    #[must_use]
    pub fn select(&self, model: &str) -> EditStyle {
        ModelFamily::select(&self.families, model)
            .map(|(_, s)| *s)
            .or(self.default)
            .unwrap_or_else(|| {
                if ModelFamily::for_model_id(model).is_some_and(|f| f.as_str() == "gpt") {
                    EditStyle::Patch
                } else {
                    EditStyle::ExactReplace
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_unknown_models_and_explicit_defaults() {
        let default = EditPolicy::default();
        for name in ["gpt-5", "openai/o3-mini", "chatgpt-latest"] {
            assert_eq!(default.select(name), EditStyle::Patch);
        }
        for name in ["anthropic/claude-opus", "unregistered", ""] {
            assert_eq!(default.select(name), EditStyle::ExactReplace);
        }
        let overridden = EditPolicy {
            default: Some(EditStyle::Patch),
            families: [(ModelFamily::new("gpt").unwrap(), EditStyle::ExactReplace)].into(),
        };
        assert_eq!(overridden.select("openai/o3-mini"), EditStyle::ExactReplace);
        assert_eq!(overridden.select("other"), EditStyle::Patch);
    }

    proptest::proptest! {
        #[test]
        fn a_more_specific_registered_family_wins_on_segment_boundaries(
            family in "[a-z]{1,8}", sub in "[a-z]{1,8}", revision in "[0-9]{1,4}"
        ) {
            let policy = EditPolicy {
                default: Some(EditStyle::Patch),
                families: [
                    (ModelFamily::new(&family).unwrap(), EditStyle::ExactReplace),
                    (ModelFamily::new(format!("{family}-{sub}")).unwrap(), EditStyle::Patch),
                ].into(),
            };
            proptest::prop_assert_eq!(policy.select(&format!("provider/{family}-{sub}-{revision}")), EditStyle::Patch);
            proptest::prop_assert_eq!(policy.select(&format!("provider/{family}-{sub}extra-{revision}")), EditStyle::ExactReplace);
        }
    }
}
