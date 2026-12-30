# Agent notes: verona-content

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns canonical content: `ContentBlock`
  (`crates/verona-content/src/block.rs`) and `Item`
  (`crates/verona-content/src/item.rs`). Adapters own provider formats;
  this crate keeps provider JSON as received.

## Rules

- No file system, environment, process or clock, and no dependency
  outside `PURE_ALLOWED`; the layout test checks only dependencies.
- Every block round-trips through `serde_json` unchanged. Nothing reshapes
  or drops the provider JSON in `NativePayload.value`, `OpaqueBlock.raw`,
  `ServerToolCallBlock.input` or `ServerToolResultBlock.content`.
- Recorded blocks still read: a new field is `#[serde(default)]` and
  skipped when empty. Readers reject an unknown `type`, so a new
  `ContentBlock` variant is a format change the PR names.
- A new variant goes in `ContentBlock::kind`, `ContentBlock::binding` and
  the tests' `every_block`. Only `ReasoningBlock` and `OpaqueBlock` carry
  a `ProviderBinding`.
- A field that gains a type still reads every recorded value. Validate
  where values enter (client input, adapters, MCP results), not on read.

## Types

- A tool call and its result hold a `ToolCallId`; a server tool call, its
  result and a `ToolCaller` hold a `ServerToolCallId` (both from
  `verona-types`). Never convert one into the other.
- Keep tool and server tool names as `verona_types::ToolName`, preserving
  the spelling even when the local registry has no matching tool.
- Use `verona_types::BindingNamespace` for every `provider` field.
- Keep `ReasoningBlock.item_id` as a `ReasoningItemId` under the recorded
  key `provider_id`. Use `ProviderFileId` for media and citation file ids.
- `MediaSource`'s `media_type` is a `verona_types::MediaType` read with
  `MediaType::deserialize_recorded`. Compare it with `MediaType::is`.

## Tests

- Unit tests in `crates/verona-content/src/block.rs`, among them
  `every_block_round_trips` and `wire_shape_is_stable`.
- `bazel test //crates/verona-content/...`
- `bazel build --config=lint //crates/verona-content/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
