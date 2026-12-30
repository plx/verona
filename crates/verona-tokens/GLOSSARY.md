# Glossary: verona-tokens

Shared terms, including baseline, estimated and billed tokens, and the Types
table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Tokenizer family**: `TokenizerFamily`
  (`crates/verona-tokens/src/estimator.rs`), the name of one tokenizer, such
  as `heuristic` or `claude-opus-4-8`. Two estimators with the same family
  must give the same count for the same text. The family is part of the count
  cache key, so an estimator whose counts change needs a new family. It is not
  the model family (`ModelFamily`).
- **Precision**: `Precision` (`crates/verona-tokens/src/estimator.rs`), how a
  count was obtained: `Heuristic` (meant to over-count), `Offline` (a local
  tokenizer) or `Exact` (the provider's own count). It is ordered from least
  to most trusted. A `TokenEstimate` pairs it with the count.
- **Estimator registry**: `EstimatorRegistry`
  (`crates/verona-tokens/src/estimator.rs`) maps an adapter id and model to a
  tokenizer family, and the family to an estimator, else falls back to the
  heuristic. The default registry knows only `ANTHROPIC_ADAPTER` and
  `OPENAI_ADAPTER`. `verona-core` passes the adapter id (`input_estimate` in
  `crates/verona-core/src/retry.rs`), so `bedrock`, `vertex` and Azure ids get
  the heuristic.
- **Heuristic**: `HeuristicEstimator`
  (`crates/verona-tokens/src/heuristic.rs`) counts one token per
  `DEFAULT_BYTES_PER_TOKEN` (3) bytes of UTF-8, rounded up. It does not
  count whole requests. The engine's request costs (`RequestCosts`,
  `crates/verona-core/src/prepare.rs`) add `MESSAGE_OVERHEAD_TOKENS` per
  message and `REQUEST_OVERHEAD_TOKENS` once to the text counts of any
  estimator.
- **Count cache**: `CountCache` (`crates/verona-tokens/src/cache.rs`), a
  bounded least-recently-used map from a [content
  digest](../../GLOSSARY.md#digests) and tokenizer family to a
  `TokenEstimate`. It is not the prompt cache or the catalog cache.
- **Whole-request count**: `TokenEstimator::count_request` counts a text-only
  `CountRequest`. Offline estimators return `None`; the Anthropic count
  endpoint answers it. The engine never asks for one. Only the scheduled
  token drift check (`crates/verona-tokens/tests/token_drift.rs`) does.
- **Frame**: the tokens a provider adds around content for each message or
  request. Text counts leave it out, and `ClaudeEstimator::count_user_message`
  (`crates/verona-tokens/src/ctok.rs`) puts it back for one user message.
- **Calibration and reconciliation**: `InputEstimate::reconcile`
  (`crates/verona-tokens/src/endpoint.rs`) compares `estimated` with the input
  the provider reported and returns a `Reconciliation`, whose `margin` is an
  inclusive tolerance in tokens. `InputEstimate::calibrate` applies a previous
  reconciliation's overhead once, and only when provider, model, tokenizer
  family and preamble override match. The caller says how much of the new
  baseline the previous request held too. If the overhead is negative, that
  part counts as its own baseline or as the whole reported input, whichever is
  less, and the rest counts in full. For an auxiliary request the flattened
  `preamble_override` field holds a [`PreambleDigest`](../../GLOSSARY.md#digests)
  in the `blake3:` form. Ordinary requests omit it. A malformed field
  makes the observation ineligible for calibration.
- **Fit to budget**: `fit_to_budget` and `fit_suffix`
  (`crates/verona-tokens/src/estimator.rs`) return a prefix and a suffix,
  respectively, cut on a `char` boundary within a `BaselineTokens` limit.
  When extending the slice never reduces its count, the cut gives the
  longest slice that fits. This limit applies to one text. The provider
  reserves a separate `TokenBudget` for admission.
