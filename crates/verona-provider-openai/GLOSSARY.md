# Glossary: verona-provider-openai

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

Words common to all adapters, such as lowering and extras key, are in the
[verona-provider glossary](../verona-provider/GLOSSARY.md).

## Terms

- **`PROVIDER`**: `"openai"` (`crates/verona-provider-openai/src/lower.rs`),
  the adapter id of the built-in OpenAI client. Every other Responses
  deployment lowers through `lower_for` under its own adapter id, which
  becomes its extras key and the namespace its native data is bound to. Only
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
  reasoning support from the bundled catalog under `openai`; a model the
  catalog does not know is treated as reasoning.
