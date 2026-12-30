# Glossary: verona-context

Shared terms, including [tokens](../../GLOSSARY.md#tokens),
[spill handles](../../GLOSSARY.md#digests) and the meanings of
[cache and compaction](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Model limits and input budget**: `ModelLimits`
  (`crates/verona-context/src/accounting.rs`), the catalog's
  `context_window`, `input_limit` and `output_limit` as `BilledTokens`.
  `ModelLimits::input_budget` is the window less the reserved output,
  capped by the input limit. `ModelLimits::thresholds` starts the soft
  pressure tier at a percentage of that budget. This crate counts no
  tokens: `verona-core` counts the built request with its own
  `RequestCosts` (`crates/verona-core/src/prepare.rs`).
- **Checked evidence** is the original validated JSON of a native success.
  `EvidenceLimits` in `crates/verona-context/src/spill/evidence.rs` bounds
  the encoded size inline and in the object store separately from the
  presentation budget. Only a complete value can be read back.
- **Spill**: `Spiller` (`crates/verona-context/src/spill.rs`) stores a
  tool's text output whole in the object store when it exceeds
  `SpillLimits`: `max_bytes` or `max_tokens` (baseline tokens), 32 KiB and
  8,000 by default. The model sees the head and the tail around a marker
  that names the spill handle and the elided line range. `SpillPolicy`
  sets limits per tool name. `TruncationRecord` reports the `original`,
  `kept`, `elided` and `output` sizes, each a `TextSize`, and the
  `ElidedLines`. `Spiller::read` returns a `SpillPage` for a `ReadWindow` of
  lines or bytes.
- **Cache placement**: `place` (`crates/verona-context/src/cache.rs`) puts
  up to `CachePolicy.max_breakpoints` `CacheMark`s on a request's elements,
  the preamble and then each item, comparing them with the previous turn's
  `CachePlan`. A `CachedPrefix` is the prefix the plan expects the provider
  to read, or asks it to write.
- **Declared and deferred tools**: `DeferredTools::select`
  (`crates/verona-context/src/tool_catalog.rs`) splits an epoch's tools.
  Deferred definitions stay in the epoch object, outside the preamble.
  `ToolReceipt` lists the names `available`, `included` and `prepared` for
  one invocation. A `FrozenMode` associates its provider spelling with
  its identity in the epoch. Each `ExposedMode` in `ToolReceipt::modes`
  resolves that spelling for the particular request.
- **Tool search and dispatch**: `tool_search` loads up to three deferred
  tools into the current region, and `call_tool` (`BuiltinTool::CallTool`) calls a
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
  under hard pressure. Entries anchored to the session are carried verbatim
  and open attempts continue.
