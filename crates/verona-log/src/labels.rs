//! A finite set of public provider and model spellings for traces (#1061).
//!
//! Keep the disclosure decision independent of registrations, routing,
//! aliases, project configuration and automatic catalog updates.

use verona_types::{ModelId, ProviderId};

use crate::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};

const UNKNOWN: &str = "unknown";
const MAX_BYTES: usize = 64;

/// Public names for a single provider and model selection. The inputs may
/// be arbitrary user text. Only literals from the reviewed table survive.
///
/// `provider()` and `model()` return typed values for checked fields. Use
/// their `as_str()` only at a boundary that requires the approved spelling.
///
/// ```
/// use verona_log::{ModelLabels, info};
/// use verona_types::{ModelId, ProviderId};
///
/// let provider = ProviderId::new(ProviderId::ANTHROPIC);
/// let selection = ModelLabels::new(&provider, &ModelId::new("team-alias"));
/// assert_eq!(selection.provider().as_str(), "anthropic");
/// assert_eq!(selection.model().as_str(), "unknown");
/// info!("selected"; provider = selection.provider(), model = selection.model());
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelLabels {
    provider: ProviderLabel,
    model: ModelLabel,
}

impl ModelLabels {
    /// No reviewed provider, including when the selection is missing.
    pub const UNKNOWN: Self = Self {
        provider: ProviderLabel(UNKNOWN),
        model: ModelLabel(UNKNOWN),
    };

    /// Look up exact spellings. An unknown provider hides both names.
    /// A known provider can be reported even when the model is unknown.
    #[must_use]
    pub fn new(provider: &ProviderId, model: &ModelId) -> Self {
        let name = provider.as_str();
        if name.len() > MAX_BYTES {
            return Self::UNKNOWN;
        }
        let Some(&(provider, models)) = APPROVED.iter().find(|(candidate, _)| name == *candidate)
        else {
            return Self::UNKNOWN;
        };
        let name = model.as_str();
        let model = if name.len() <= MAX_BYTES
            && let Ok(index) = models.binary_search(&name)
        {
            models[index]
        } else {
            UNKNOWN
        };
        Self {
            provider: ProviderLabel(provider),
            model: ModelLabel(model),
        }
    }

    /// The approved registration name, or `unknown`.
    #[must_use]
    pub const fn provider(self) -> ProviderLabel {
        self.provider
    }

    /// The approved model name for this provider, or `unknown`.
    #[must_use]
    pub const fn model(self) -> ModelLabel {
        self.model
    }
}

/// A reviewed provider spelling from [`ModelLabels`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderLabel(&'static str);

/// A reviewed model spelling from [`ModelLabels`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelLabel(&'static str);

macro_rules! label {
    ($ty:ty) => {
        impl $ty {
            /// Only a reviewed literal or `unknown`, never the input buffer.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                self.0
            }
        }

        impl Loggable for $ty {
            type Policy = Rules<Public>;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                out.text(self.0)
            }
        }
    };
}

label!(ProviderLabel);
label!(ModelLabel);

// Reviewed against the built-in registrations and bundled models of
// 2026-12-22. Keep names sorted per provider. A refresh grants no approval.
const APPROVED: &[(&str, &[&str])] = &[
    (
        ProviderId::ANTHROPIC,
        &[
            "claude-fable-5",
            "claude-fable-5-1",
            "claude-fable-5-2",
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-haiku-5-5",
            "claude-opus-4-5",
            "claude-opus-4-5-20251101",
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-4-6",
            "claude-sonnet-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5-6",
        ],
    ),
    (
        ProviderId::GOOGLE,
        &[
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
            "gemini-2.5-pro",
            "gemini-3-flash-preview",
            "gemini-3.1-flash-lite",
            "gemini-3.1-pro-preview",
            "gemini-3.1-pro-preview-customtools",
            "gemini-3.5-flash",
            "gemini-3.5-flash-lite",
            "gemini-3.6-flash",
            "gemini-3.7-flash",
            "gemini-3.8-flash",
            "gemini-4-argon",
            "gemini-4-carbon",
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-flash-latest",
            "gemini-flash-lite-latest",
            "gemini-pro-latest",
            "gemma-4-26b-a4b-it",
            "gemma-4-31b-it",
        ],
    ),
    (
        ProviderId::OPENAI,
        &[
            "gpt-4.1",
            "gpt-4.1-mini",
            "gpt-4o",
            "gpt-4o-2024-08-06",
            "gpt-4o-2024-11-20",
            "gpt-4o-mini",
            "gpt-5",
            "gpt-5-mini",
            "gpt-5-nano",
            "gpt-5-pro",
            "gpt-5.1",
            "gpt-5.2",
            "gpt-5.2-pro",
            "gpt-5.3-codex",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5.4-nano",
            "gpt-5.4-pro",
            "gpt-5.5",
            "gpt-5.5-pro",
            "gpt-5.6",
            "gpt-5.6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-6-astra",
            "gpt-6-astra-healthcare",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-6.1-sol",
            "gpt-6.1-sol-healthcare",
            "gpt-6.1-terra",
            "gpt-6.2-astra",
            "gpt-6.2-astra-healthcare",
            "gpt-6.2-sol",
            "gpt-6.2-sol-healthcare",
            "gpt-daybreak-blue-latest",
            "gpt-daybreak-red-latest",
            "o3",
            "o3-pro",
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::{APPROVED, MAX_BYTES, ModelId, ModelLabels, ProviderId, UNKNOWN};
    use crate::{Context, render};

    #[test]
    fn table_contains_only_short_unique_names_and_every_pair_round_trips() {
        let check =
            |s: &str| {
                assert!(!s.is_empty() && s.len() <= MAX_BYTES && s != UNKNOWN);
                assert!(s.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'-')));
            };
        let strict = Context::strict();
        assert!(APPROVED.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for &(provider, models) in APPROVED {
            check(provider);
            assert!(!models.is_empty(), "no reviewed model for {provider}");
            assert!(models.windows(2).all(|pair| pair[0] < pair[1]));
            for &model in models {
                check(model);
                let labels = ModelLabels::new(&ProviderId::new(provider), &ModelId::new(model));
                assert_eq!(render(&strict, &labels.provider()), provider);
                assert_eq!(render(&strict, &labels.model()), model);
            }
        }
    }
}
