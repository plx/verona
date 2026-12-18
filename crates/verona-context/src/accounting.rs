//! The limits of a resolved model, and the budget they leave a prepared
//! request (spec 10.1). Owned by #104.
//!
//! [`ModelLimits`] reads the resolved model's limits from the catalog and
//! turns them into an input budget and the [`PressureThresholds`] that
//! [`verona_model::pressure`] measures against.
//!
//! This module counts no tokens. `verona-core` counts the built request, as
//! the model will see it, with `RequestCosts`, and takes its pressure
//! thresholds from here through `fit_thresholds` (both in its `prepare`
//! module).

use verona_catalog::model::Model;
use verona_model::pressure::{PressureThresholds, ThresholdError};
use verona_types::BilledTokens;

/// The limits of a resolved model that bound a prepared request, in the
/// provider's billed tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModelLimits {
    /// The context window: input and output together.
    pub context_window: BilledTokens,
    /// The most input tokens, when the provider caps input below the
    /// context window.
    pub input_limit: Option<BilledTokens>,
    /// The most output tokens in one response.
    pub output_limit: BilledTokens,
}

impl ModelLimits {
    /// The limits the catalog lists for `model`.
    #[must_use]
    pub const fn of(model: &Model) -> Self {
        Self {
            context_window: BilledTokens::new(model.context_window),
            input_limit: match model.input_limit {
                Some(limit) => Some(BilledTokens::new(limit)),
                None => None,
            },
            output_limit: BilledTokens::new(model.output_limit),
        }
    }

    /// The most a prepared request may hold when `reserved_output` tokens
    /// are kept for the response.
    ///
    /// The window less the reservation, capped by the input limit when
    /// there is one. A reservation above the output limit is reduced to it,
    /// since the response can never use more.
    #[must_use]
    pub const fn input_budget(&self, reserved_output: BilledTokens) -> BilledTokens {
        let reserved = if reserved_output.get() < self.output_limit.get() {
            reserved_output
        } else {
            self.output_limit
        };
        let window = self.context_window.saturating_sub(reserved);
        match self.input_limit {
            Some(limit) if limit.get() < window.get() => limit,
            _ => window,
        }
    }

    /// Pressure thresholds for this model: the budget is
    /// [`input_budget`](Self::input_budget), and the soft tier begins at
    /// `soft_percent` of it. A percentage above 100 is treated as 100.
    ///
    /// # Errors
    ///
    /// None in practice, since the soft threshold never exceeds the budget;
    /// the [`ThresholdError`] is passed through from
    /// [`PressureThresholds::new`].
    pub fn thresholds(
        &self,
        reserved_output: BilledTokens,
        soft_percent: u8,
    ) -> Result<PressureThresholds, ThresholdError> {
        let budget = self.input_budget(reserved_output).get();
        let percent = u128::from(soft_percent.min(100));
        let soft = u64::try_from(u128::from(budget) * percent / 100).unwrap_or(budget);
        PressureThresholds::new(soft, budget)
    }
}

impl From<&Model> for ModelLimits {
    fn from(model: &Model) -> Self {
        Self::of(model)
    }
}

#[cfg(test)]
mod tests {
    use verona_catalog::model::{Features, Modalities, ModelKind, ModelStatus};
    use verona_model::pressure::PressureTier;
    use verona_types::{ModelId, ProviderId};

    use super::*;

    fn billed(count: u64) -> BilledTokens {
        BilledTokens::new(count)
    }

    #[test]
    fn budget_and_thresholds_from_model_limits() {
        let limits = ModelLimits {
            context_window: billed(200_000),
            input_limit: None,
            output_limit: billed(32_000),
        };
        assert_eq!(limits.input_budget(billed(8_000)), billed(192_000));
        assert_eq!(
            limits.input_budget(billed(1_000_000)),
            billed(168_000),
            "capped at output"
        );
        let capped = ModelLimits {
            input_limit: Some(billed(150_000)),
            ..limits
        };
        assert_eq!(capped.input_budget(billed(8_000)), billed(150_000));

        let t = limits.thresholds(billed(8_000), 80).unwrap();
        assert_eq!(t.budget_tokens(), 192_000);
        assert_eq!(t.soft_tokens(), 153_600);
        assert_eq!(
            limits.thresholds(billed(8_000), 250).unwrap().soft_tokens(),
            192_000
        );

        assert_eq!(t.tier(150_000), PressureTier::Fits);
        assert_eq!(t.tier(190_000), PressureTier::Soft);
        assert_eq!(t.tier(200_000), PressureTier::Hard);
    }

    #[test]
    fn limits_come_from_the_catalog() {
        let model = Model {
            provider: ProviderId::new("anthropic"),
            id: ModelId::new("test-model"),
            aliases: vec![],
            name: "Test".into(),
            kind: ModelKind::Llm,
            context_window: 100_000,
            input_limit: Some(90_000),
            output_limit: 8_000,
            pricing: None,
            modalities: Modalities::text(),
            features: Features::default(),
            knowledge_cutoff: None,
            release_date: None,
            deprecation_date: None,
            status: ModelStatus::Stable,
        };
        let limits = ModelLimits::from(&model);
        assert_eq!(limits.context_window, billed(100_000));
        assert_eq!(limits.input_limit, Some(billed(90_000)));
        assert_eq!(limits.input_budget(billed(8_000)), billed(90_000));
    }
}
