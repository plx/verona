# Review notes: verona-context

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-context`.

- Spilled output is never silently lost (`src/spill.rs`). Text over either
  `SpillLimits` bound is stored whole before the model sees its head and
  tail, what the model sees stays within both bounds, and every cut
  returns a `TruncationRecord`. `SpillHandle`'s text form, `spill:` and 64
  hex digits, appears in model-visible markers and is parsed back from
  model input, so it stays byte-identical.
- A limit the model sees is enforced in the unit its schema advertises.
  `archive_search` counts characters, as its `maxLength` does. Today
  `tool_search` advertises 256 characters and checks 256 bytes (#738).
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))
- `place` (`src/cache.rs`) depends only on the request and the previous
  plan. A change to the element order or the mark priorities in its module
  docs moves the cached prefix, so every provider bills it again; the PR
  says so. No mark is kept past the first changed element.
  ([spec 4.6](../../docs/spec/data-model.md#46-retention-classes-and-carry))
- A resumed epoch binds only the tools its frozen preamble advertised:
  `installed` checks the source id, such as `preamble:verona:call_tool`,
  and `ArchiveTools::install` does the same. A new epoch-bound tool follows
  this rule. `DeferredTools` is stored in the epoch object with each
  definition's `ToolMeta`, so its JSON stays readable.
  ([spec 4.3](../../docs/spec/data-model.md#43-epochs-and-the-preamble))
- Search and dispatch tools neither contact a source nor run a target:
  `tool_search` selects from the frozen inventory, and only the scheduler
  commits a load and authorizes a `call_tool` target with that target's
  own checks. The archive tools are bound to one project and session, and
  call arguments cannot widen them.
- `Spiller` and the archive tools reach the object store and SQLite, which
  block. Async code calls them on a blocking thread, as `archive_search` does
  (`src/archive.rs`). Today `verona-core`'s spill reader resolves a whole
  spilled object inline (#793).
- `Accountant` and `PathAccount` count `BaselineTokens`, and `ModelLimits`
  and `Headroom` hold `BilledTokens`. `PathAccount::headroom`,
  `PathAccount::measure` and its `TokenCosts` impl take the baseline total
  as billed with `BaselineTokens::as_uncalibrated_billed`, and their docs
  say the result is not calibrated. A new caller that has an
  `InputEstimate` for the request converts with `at_baseline` instead. No
  code outside `src/accounting.rs` uses them: `verona-core` measures
  requests with its own `RequestCosts`.
  ([GLOSSARY.md](../../GLOSSARY.md#tokens))
