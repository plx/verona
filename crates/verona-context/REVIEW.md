# Review notes: verona-context

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-context`.

- Spilled output is never silently lost (`src/spill.rs`). Text over either
  `SpillLimits` bound is stored whole before the model sees its head and
  tail, what the model sees stays within both bounds, and every cut
  returns a `TruncationRecord`. `SpillHandle`'s text form, `spill:` and 64
  hex digits, appears in model-visible markers and is parsed back from
  model input, so it stays byte-identical.
- A native evidence object is complete, checked and separate from text
  spills. A short read, contract mismatch or missing object must fail
  before rendering any part of the value.
- `ReadWindow` and `SpillPage` keep their JSON. Their lines are
  `LineNumber`s, an empty page's `first_line` and `last_line` are `None` and
  serialize as 0, and a window's `start` of 0 still reads as line 1.
  `TruncationRecord` and the marker write `ElidedLines` as a first and a last
  line, the last one below the first for an empty middle.
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))
- A limit the model sees is enforced in the unit its schema advertises.
  `archive_search` and `tool_search` count characters, as `maxLength` does.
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
- Check native mode collisions against the entire qualified inventory.
  An exposed mode in `ToolReceipt::modes` names the exact provider
  spelling, qualified source, export, mode and revision in the generating
  request. Omitted and partial definitions confer no authority. Test a
  same-batch guess and a retained call pair after a fold (#1593).
  A mode load without a revision tag belongs only to a legacy epoch.
  Preserve its original spelling and system prefix on resume.
- Search and dispatch tools neither contact a source nor run a target:
  `tool_search` selects from the frozen inventory, and only the scheduler
  commits a load and authorizes a `call_tool` target with that target's
  own checks. The archive tools are bound to one project and session, and
  call arguments cannot widen them.
- `Spiller` and the archive tools reach the object store and SQLite, which
  block. Async code calls them on a blocking thread, as `archive_search` does
  (`src/archive.rs`). A page read resolves the whole spilled object, however
  short the page is.
- `ModelLimits` (`src/accounting.rs`) holds `BilledTokens`, the provider's
  units, and counts nothing: `verona-core` measures requests with its own
  `RequestCosts`. ([GLOSSARY.md](../../GLOSSARY.md#tokens))
