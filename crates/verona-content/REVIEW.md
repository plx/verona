# Review notes: verona-content

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-content`.

- Every block still round-trips through `serde_json` unchanged (module
  docs of `src/block.rs`). Provider JSON in `NativePayload.value`,
  `OpaqueBlock.raw`, `ServerToolCallBlock.input` and
  `ServerToolResultBlock.content` is kept as received: nothing reshapes,
  normalizes or drops it. A new block or field is in `every_block`, so
  `every_block_round_trips` covers it.
- Blocks written before the PR still read. Items are stored as JSON
  objects that the journal references (`put_json(&item)` in
  `crates/verona-core/src/commands.rs`). A new field is optional on read
  (`#[serde(default)]`) and skipped when empty, like the existing optional
  fields, and `wire_shape_is_stable` keeps its expected JSON.
  ([spec 3.2](../../docs/spec/data-model.md#32-event-envelope))
- Provider content that Verona does not model goes in an `OpaqueBlock`. A
  reader rejects a block whose `type` it does not know
  (`unknown_block_type_is_an_error`), so a new `ContentBlock` variant is
  a format change that the PR names.
- A field that gains a type still reads every value that a provider or an older
  writer recorded: values are checked where they enter, such as client input,
  adapters and MCP results, not when a block is read. `media_type` reads
  through `MediaType::deserialize_recorded`, which keeps a recorded value that
  does not validate. Binding namespaces, model ids and the ids of calls,
  reasoning items and provider files accept any string. The recorded key for
  `ReasoningBlock.item_id` stays `provider_id`. ([GLOSSARY.md](GLOSSARY.md))
- Only `ReasoningBlock` and `OpaqueBlock` carry a `ProviderBinding`: a
  copy keeps its text and tool calls, so those are never bound.
  `ProviderBinding::readable_by` checks only the reader; the caller checks
  the entry and the epoch. A new variant is named in `ContentBlock::kind`
  and `ContentBlock::binding`, and `kind` returns its serde tag
  (`kind_matches_the_serialized_tag`).
  ([spec 4.5](../../docs/spec/data-model.md#45-provider-bound-content))
