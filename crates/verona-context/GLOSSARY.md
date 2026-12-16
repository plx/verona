# Glossary: verona-context

Shared terms, including [tokens](../../GLOSSARY.md#tokens),
[spill handles](../../GLOSSARY.md#digests) and the meanings of
[cache and compaction](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Entry cost and path account**: `Accountant`
  (`crates/verona-context/src/accounting.rs`) counts each context entry
  with a `TokenEstimator`, so its costs are `BaselineTokens`, cached by
  content digest and tokenizer family. `PathAccount` sums them per attempt,
  per scope and for the path. No code outside that file uses either:
  `verona-core` counts the built request with its own `RequestCosts`
  (`crates/verona-core/src/prepare.rs`) and uses only `ModelLimits` from
  here.
- **Model limits and input budget**: `ModelLimits`, the catalog's
  `context_window`, `input_limit` and `output_limit` as `BilledTokens`.
  `ModelLimits::input_budget` is the window less the reserved output,
  capped by the input limit. `ModelLimits::thresholds` starts the soft
  pressure tier at a percentage of that budget.
- **Headroom**: `Headroom`, a request size against a budget, both
  `BilledTokens`. `PathAccount::headroom` fills its `estimated_tokens` with
  the baseline total taken as billed, uncalibrated
  (`BaselineTokens::as_uncalibrated_billed`), not with an estimate in the
  root glossary's sense.
- **Spill**: `Spiller` (`crates/verona-context/src/spill.rs`) stores a
  tool's text output whole in the object store when it exceeds
  `SpillLimits`: `max_bytes` or `max_tokens` (baseline tokens), 32 KiB and
  8,000 by default. The model sees the head and the tail around a marker
  that names the spill handle and the elided line range. `SpillPolicy`
  sets limits per tool name. `TruncationRecord` reports the `original`,
  `kept`, `elided` and `output` sizes, each a `TextSize`.
- **Cache placement**: `place` (`crates/verona-context/src/cache.rs`) puts
  up to `CachePolicy.max_breakpoints` `CacheMark`s on a request's elements,
  the preamble and then each item, comparing them with the previous turn's
  `CachePlan`. A `CachedPrefix` is the prefix the plan expects the provider
  to read, or asks it to write.
- **Declared and deferred tools**: `DeferredTools::select`
  (`crates/verona-context/src/tool_catalog.rs`) splits an epoch's tools.
  Deferred definitions stay in the epoch object, outside the preamble.
  `ToolReceipt` lists the names `available`, `included` and `prepared` for
  one invocation.
- **Tool search and dispatch**: `tool_search` loads up to three deferred
  tools into the current region, and `call_tool` (`DISPATCH`) calls a
  loaded tool for providers without an inline tool mechanism
  (`crates/verona-context/src/tool_search.rs`). Each is bound only when its
  built-in source is in the frozen preamble (`installed`).
- **Archive tools**: `archive_search` and `archive_load` (`ArchiveTools`,
  `crates/verona-context/src/archive.rs`), bound by the host to one project
  id and session; call arguments cannot widen them. See archive in the
  [verona-store glossary](../verona-store/GLOSSARY.md).
- **Compaction handoff**: `Handoff`
  (`crates/verona-context/src/compaction.rs`), the facts that replace a
  working sequence with a summary written by the `compaction` role (`ROLE`)
  under hard pressure. Anchored entries are carried verbatim and open
  attempts continue.
