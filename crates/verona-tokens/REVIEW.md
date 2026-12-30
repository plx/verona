# Review notes: verona-tokens

Apply the [root checklist](../../REVIEW.md) first. These items cover the
token estimators, the count cache and calibration.

- An estimator whose count changes for any text gets a new
  `TokenizerFamily` id, because the id keys `CountCache` and calibration.
  The ids embed the `ctok-rs` and `tiktoken-rs` versions pinned in the root
  `Cargo.toml` (`FAMILIES` in `src/ctok.rs`, `ENCODINGS` in
  `src/tiktoken.rs`), so bumping a pin renames them. A change to Claude
  counts is checked with the live drift test, which CI runs only on an
  opt-in schedule ([token drift](../../docs/testing/token-drift.md)).
- A baseline count is a `BaselineTokens` and an estimated, reported or
  budget count a `BilledTokens`. Code converts one kind to the other only
  with `InputEstimate::at_baseline` for a whole request,
  `BaselineTokens::as_uncalibrated_billed` where no observation exists and
  the docs say the result is uncalibrated, or a marginal conversion for a
  difference. A `get()` on one kind fed to the other's `new()` bypasses
  calibration. `adjusted` (`src/endpoint.rs`) stays private.
  ([GLOSSARY.md](../../GLOSSARY.md#tokens))
- `InputEstimate` and `Reconciliation` (`src/endpoint.rs`) keep a serde
  form that older journals can read. verona-core stores them in each
  `TransportAttempt`, and `TransportAttempt::reconciliation_from` drops
  what it cannot parse, so a rename silently loses calibration
  (`crates/verona-core/src/retry.rs`).
- Every estimator counts the empty string as zero. `fit_to_budget` and
  `fit_suffix` stay within budget even when extending a slice makes it
  cheaper. `HeuristicEstimator` over-counts and never counts a longer text
  as fewer tokens. `Precision` stays ordered from least to most trusted,
  as its derived `Ord` promises.
- `EstimatorRegistry::family_for` takes an `AdapterId` and a model.
  `ClaudeEstimator` and `TiktokenEstimator` check their adapter ids before
  looking up the model. Cloud deployments retain the heuristic fallback.
