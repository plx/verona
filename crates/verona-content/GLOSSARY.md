# Glossary: verona-content

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Content block**: one unit of model-visible content, `ContentBlock`
  (`crates/verona-content/src/block.rs`), tagged by `type` in JSON: `text`,
  `reasoning`, `tool_call`, `tool_result`, `image`, `document`,
  `server_tool_call`, `server_tool_result` or `opaque`.
- **Item**: one role's blocks in order, `Item`
  (`crates/verona-content/src/item.rs`), the unit a canonical request
  orders. It is not one provider message: an adapter may merge items or
  split one. Its `Role` is the author, `user`, `assistant` or `system`; see
  [Role](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Provider-bound block**: a block that carries a `ProviderBinding`; only
  `ReasoningBlock` and `OpaqueBlock` can
  (`crates/verona-content/src/block.rs`). It is replayed only from its
  original entry, in its original epoch, to a model that can read it.
  `ProviderBinding::readable_by` checks the reader, and the caller checks
  the entry and epoch. The binding's `provider` is the
  [binding namespace](../../GLOSSARY.md#provider). Its `model`, a `ModelId`,
  is set only when no other model can read the block.
- **Format provider**: the `provider` field of `NativePayload`, `OpaqueBlock`,
  `ServerToolCallBlock`, `ServerToolResultBlock` and `MediaSource::File`
  (`crates/verona-content/src/block.rs`): the provider whose JSON format, or
  file store, the value is in. A lowerer omits a block from another provider
  and records the omission (`lower_opaque`,
  `crates/verona-provider-anthropic/src/lower.rs`). Like the binding, each
  field holds a `verona_types::BindingNamespace`.
- **Reasoning item id** (`ReasoningBlock.item_id`, a `ReasoningItemId`)
  identifies one item returned by a provider. The recorded key
  `provider_id` predates this name.
- **Provider file id** (`ProviderFileId`) identifies a file in a provider's
  store. Both `MediaSource::File` and `CitationTarget::File` carry it in
  `file_id` (`crates/verona-content/src/block.rs`).
- **Native payload**: `NativePayload`
  (`crates/verona-content/src/block.rs`), provider JSON kept verbatim so the
  same provider gets it back unchanged, as in `Citation.native` and
  `ReasoningBlock.native`. `TextBlock.native` holds only the fields of the
  message around the text that the provider asks for, such as an OpenAI
  message's `phase`. No omission is recorded when another provider gets the
  text without them.
- **Opaque block**: `OpaqueBlock` (`crates/verona-content/src/block.rs`),
  provider content Verona does not model, kept in `raw` exactly as
  received.
- **Toolset**: `ToolCallBlock.toolset` (`crates/verona-content/src/block.rs`),
  the provider's group for a tool, such as Anthropic's `computer`. It is not
  the namespace of a [qualified tool name](../../GLOSSARY.md#tool-names).
- **Media source**: where an image's or document's content comes from,
  `MediaSource` (`crates/verona-content/src/block.rs`): `base64`, `text`,
  `url` or `file`. Its `media_type` is a `verona_types::MediaType`,
  compared without regard to case or parameters. It reads leniently, so a
  recorded value that does not validate still loads, keeps its text and
  matches no type.
