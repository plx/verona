# Glossary: verona-provider-openai

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

Words common to all adapters, such as lowering and extras key, are in the
[verona-provider glossary](../verona-provider/GLOSSARY.md).

## Terms

- **OpenAI namespace** is `OPENAI_NAMESPACE` for `OPENAI_ADAPTER`.
  `BindingNamespace::for_adapter` (`crates/verona-types/src/provider.rs`)
  names each Responses deployment's extras and native data after its id. Only
  the built-in adapter uses native client tool search
  (`crates/verona-provider-openai/src/lower/search.rs`), and only for GPT-5.4
  and later; every other case sends the tool load's manual.
- **Responses transport**: `ResponsesTransport`
  (`crates/verona-provider-openai/src/client.rs`), pooled HTTP and SSE for one
  Responses deployment, bound to one `AdapterInfo`. `OpenAiClient`, `Azure`
  (`crates/verona-provider-cloud/src/azure.rs`) and `OpenResponsesClient`
  (`crates/verona-provider-compat/src/responses.rs`) send through it. It
  passes the adapter id as the quota scope and to
  `StreamDecoder::with_provider`.
- **Wire index**: the Responses `output_index` and `content_index` of a stream
  event, which key the decoder's blocks as a `WireIndex`
  (`crates/verona-provider-openai/src/stream.rs`). The decoder assigns its own
  block index when each block first appears. Never use a wire index as a
  block index.
- **Message phase**: the `phase` that a Responses server gives an assistant
  message, `commentary` before a tool call or `final_answer`. The decoder
  keeps it on each text block of the message, in `TextBlock.native`
  (`phase_payload`, `crates/verona-provider-openai/src/wire.rs`), and
  `lower_for` sends it back only to the same binding namespace. It is not the
  decoder's private `Phase`, which is the state of the stream.
- **Stateless reasoning replay**: `lower_for` sends `store: false` and, when
  the model reasons, asks for `reasoning.encrypted_content`. The completed
  reasoning item carries the encrypted payload, which `lower_for` replays only
  from an original item whose binding this adapter id and model can read
  (`crates/verona-provider-openai/src/lower.rs`). Each request carries the
  whole history.
- **Responses rules**: `ResponsesRules`
  (`crates/verona-provider-openai/src/cuts.rs`), the Responses answer to when
  a protocol group (spec 4.4) is complete. A call and its output are linked by
  `call_id` and other items may sit between them, unlike the Messages
  adjacency rule. `StoreMaterializer::with_dialect`
  (`crates/verona-core/src/scope_tools/materialize.rs`) picks these rules for
  the Responses dialect. Replay takes the dialect an invocation recorded, so
  a recorded Azure or Open Responses invocation gets these rules too. One
  recorded before inputs carried a dialect gets them only under the adapter
  id `openai`.
- **Rejection**: `Rejection` (`crates/verona-provider-openai/src/lower.rs`),
  why `lower` refused a request. It converts into `LowerError`. `lower` reads
  reasoning, image and PDF support from the bundled catalog under `openai`.
  `lower_with_catalog` reads the supplied catalog. Both keep all three
  capabilities for an unknown model.
