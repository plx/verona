# Agent notes: verona-tokens

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns offline token estimation (`TokenEstimator`, `EstimatorRegistry`),
  prefix and suffix fitting (`fit_to_budget` and `fit_suffix` in
  `crates/verona-tokens/src/estimator.rs`), the Claude and OpenAI tokenizers,
  `CountCache` and calibration (`InputEstimate`).
- `verona-provider` depends on this crate, so outside tests it uses no
  provider or catalog type. The Anthropic count endpoint is
  `AnthropicClient::token_estimator`, in that adapter.

## Rules

- An estimator whose count changes for any text gets a new
  `TokenizerFamily` id, which keys the cache and calibration. The ids in
  `FAMILIES` and `ENCODINGS` spell out the pinned `ctok-rs` and
  `tiktoken-rs` versions, so a PR that bumps a pin renames them.
- Convert `BaselineTokens` to `BilledTokens` only through
  `InputEstimate::at_baseline` or a conversion that
  `crates/verona-types/src/tokens.rs` lists, never through `get()` and
  `new()`. Keep `adjusted` private.
- A negative overhead must not outlive the content that can have caused it.
  Pass to `calibrate` as `kept` only what the sampled request held too. A
  value that is too large makes the estimate too low.
- `InputEstimate` and `Reconciliation` keep a serde form older journals
  read. Omit `preamble_override` for ordinary requests. Auxiliary requests
  use a prefixed `PreambleDigest` from `crates/verona-tokens/src/endpoint.rs`.
  `verona-core` drops calibration it cannot parse.
- Every estimator counts `""` as zero, and `HeuristicEstimator` over-counts
  and never shrinks as text grows. `Precision` stays ordered by trust.
- Pick a tokenizer from the `AdapterId` and model. Bedrock, Vertex and
  Azure use the heuristic even when they share a wire dialect with a
  built-in adapter.

## Types

- `CountCache` keys counts by `verona_types::Blake3Digest`; pass a stored
  object's digest to `count_with_digest` rather than hashing the text
  again. `TokenizerFamily` is not the catalog's `ModelFamily`.
  `InputEstimate.provider` is a registration key, `verona_types::ProviderId`.

## Tests

- `bazel test //crates/verona-tokens/...`
- `bazel build --config=lint //crates/verona-tokens/...`
- A change to Claude counts needs the live drift test, which CI runs only
  on an opt-in schedule ([token drift](../../docs/testing/token-drift.md)).

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
