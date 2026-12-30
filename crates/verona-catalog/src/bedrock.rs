//! Claude model IDs for Amazon Bedrock (#222).
//!
//! [Documented foundation IDs and inference profiles](https://platform.claude.com/docs/en/build-with-claude/claude-on-amazon-bedrock).
//! A profile changes routing. Never infer one from the host's region or
//! silently replace a profile with a different one.

use verona_types::ModelIdParts;

/// A Bedrock deployment and its corresponding Messages model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claude<'a> {
    /// The exact model ID used in the Bedrock operation path.
    pub deployment: &'a str,
    /// The model ID used by the Anthropic catalog and lowering rules.
    pub messages: &'static str,
}

const FOUNDATION_IDS: &[&str] = &[
    "anthropic.claude-fable-5-2",
    "anthropic.claude-fable-5-1",
    "anthropic.claude-fable-5",
    "anthropic.claude-opus-5-6",
    "anthropic.claude-opus-5-5",
    "anthropic.claude-opus-5",
    "anthropic.claude-opus-4-8",
    "anthropic.claude-opus-4-7",
    "anthropic.claude-opus-4-6-v1",
    "anthropic.claude-opus-4-5-20251101-v1:0",
    "anthropic.claude-sonnet-5-6",
    "anthropic.claude-sonnet-5-5",
    "anthropic.claude-sonnet-5",
    "anthropic.claude-sonnet-4-6",
    "anthropic.claude-haiku-5-5",
    "anthropic.claude-haiku-4-5-20251001-v1:0",
];

/// Map a catalog name, foundation ID or explicit cross-region profile.
/// Plain catalog names select the base ID. Models requiring a profile must
/// be addressed with that profile, for example `us.anthropic.claude-sonnet-4-6`.
/// Availability in the caller's AWS region and account is checked by Bedrock.
#[must_use]
pub fn claude(id: &str) -> Option<Claude<'_>> {
    let parts = ModelIdParts::parse(id);
    if !parts.routing().is_empty() {
        return None;
    }
    // A foundation ID's platform prefix is the vendor, `anthropic.`, and a
    // profile's is a region and the vendor. A catalog name has none.
    let explicit = match parts.platform().strip_suffix("anthropic.") {
        Some("" | "global." | "us." | "eu." | "jp." | "au.") => true,
        None if parts.platform().is_empty() => false,
        _ => return None,
    };
    FOUNDATION_IDS.iter().find_map(|&foundation| {
        let foundation_parts = ModelIdParts::parse(foundation);
        let messages = foundation_parts.base();
        if explicit {
            (parts.name() == foundation_parts.name()).then_some(Claude {
                deployment: id,
                messages,
            })
        } else {
            names_catalog_model(&parts, &foundation_parts).then_some(Claude {
                deployment: foundation,
                messages,
            })
        }
    })
}

/// Whether `id` is a catalog name of the model `foundation` deploys: its base
/// ID, or its base ID and the snapshot date the foundation ID carries, as in
/// `claude-haiku-4-5-20251001`.
fn names_catalog_model(id: &ModelIdParts<'_>, foundation: &ModelIdParts<'_>) -> bool {
    let date = foundation.claude().and_then(|claude| claude.date());
    id.base() == foundation.base()
        && (id.suffix().is_empty()
            || id
                .suffix()
                .strip_prefix('-')
                .is_some_and(|suffix| Some(suffix) == date))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_aliases_choose_a_foundation_and_explicit_profiles_are_stable() {
        let catalog = crate::snapshot::bundled().unwrap();
        for &foundation in FOUNDATION_IDS {
            let model = claude(foundation).unwrap();
            assert!(catalog.get("anthropic", model.messages).is_some());
            assert_eq!(claude(model.messages), Some(model));
        }
        assert_eq!(
            claude("claude-haiku-4-5-20251001"),
            claude("anthropic.claude-haiku-4-5-20251001-v1:0")
        );
        assert_eq!(
            claude("claude-opus-4-6").unwrap().deployment,
            "anthropic.claude-opus-4-6-v1"
        );
        for messages in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            for prefix in ["", "global.", "us."] {
                let deployment = &format!("{prefix}anthropic.{messages}");
                assert_eq!(
                    claude(deployment),
                    Some(Claude {
                        deployment,
                        messages
                    })
                );
            }
        }
        assert!(claude("other.claude-opus-4-6").is_none());
        assert!(claude("unknown.anthropic.claude-sonnet-4-6").is_none());
        assert!(claude("us.claude-sonnet-4-6").is_none());
    }

    proptest::proptest! {
        #[test]
        fn a_routing_prefix_is_never_rewritten(
            prefix in proptest::sample::select(vec!["us", "global", "au", "jp", "eu"]),
            model in proptest::sample::select(FOUNDATION_IDS),
        ) {
            let id = format!("{prefix}.{model}");
            let deployment = claude(&id).unwrap();
            assert_eq!(deployment.deployment, id);
            assert_eq!(deployment.messages, claude(model).unwrap().messages);
        }
    }
}
