# OpenAI Responses adapter

`verona_provider_openai::lower::lower` prepares the exact JSON bytes for a streaming, stateless Responses invocation. Its input is a provider-neutral `CanonicalRequest`. Lowering runs offline and returns the frozen bytes, their source map and transformation records. The adapter requests encrypted reasoning items with `store: false`. It replays an encrypted item only from an original entry whose binding permits the target model.

Sources map to JSON pointers in the encoded body. The first preamble instruction uses the top-level `instructions` field. Subsequent instruction blocks are separate system messages at the beginning of `input`. Calls and results are individual items linked by `call_id`, including when several results arrive in a different order. Ordinary message content stays grouped until an intervening call, result or reasoning item requires a new wire item.

The text of an assistant item is sent as `output_text`, and the text of a user or system item as `input_text`. The API refuses anything but output text and refusals in an assistant message, so the lowerer rejects an image or a file there. It sends the text of an inline text document and records the conversion. [OpenAI support on assistant messages](https://community.openai.com/t/responseinputtext-cannot-be-used-in-easyinputmessage-with-role-assistant/1402481)

An OpenAI assistant message can carry a `phase`: `commentary` before a tool call, or `final_answer`. OpenAI asks clients to send it back with the message. The decoder keeps it with each text block of the message, and the lowerer returns it to the provider that sent it. Neighboring text with a different phase, or with none, goes out as a separate message. Another provider gets the text without the phase, and no omission is recorded. [Responses request reference](https://developers.openai.com/api/reference/resources/responses/methods/create) · [Reasoning guide](https://developers.openai.com/api/docs/guides/reasoning)

Canonical controls own the model, history, tool definitions, tool choice, output limit and reasoning settings. The lowerer rejects conflicting extras. It accepts typed OpenAI extras such as `text`, `metadata`, and `prompt_cache_key`. Explicit cache placement and unavailable citation annotations are recorded in the transformations. [Responses request reference](https://developers.openai.com/api/reference/resources/responses/methods/create) · [Reasoning guide](https://developers.openai.com/api/docs/guides/reasoning)

## Decode a streamed response

Pass the response body’s byte stream and a cancellation token to `stream::StreamDecoder::into_stream`. It yields canonical events as text, citations, tool arguments and reasoning arrive. The adapter uses the final reasoning item’s encrypted payload for replay. Unknown events retain their native data. A failure after output begins carries a partial response, including usable output and usage delivered by the terminal failure frame. [Decoder and runnable example](src/stream.rs) · [OpenAI streaming guide](https://developers.openai.com/api/docs/guides/streaming-responses)

## Sending a request

Create an `OpenAiClient` from `verona_provider_openai::client`. Its `ProviderAdapter` implementation sends the frozen bytes returned by `lower` to `https://api.openai.com/v1/responses`. Pass runtime `Credentials::ApiKey` or `Credentials::BearerToken` to `stream`. Both use the HTTP Bearer scheme. To use an API gateway, pass its versioned root to `with_base_url`, for example `https://gateway.example/proxy/v1`. The client appends `/responses`. Set account headers with `with_organization` and `with_project`.

The returned stream includes tool calls, final content and usage. Feed the assistant blocks and a tool result with the matching call ID into the next canonical request. A cancellation token applies while connecting and reading. Rate limits and overload errors carry the server's retry delay when available. Quota and billing failures require an account change.

Run `bazel test //crates/verona-provider-openai:client_test` for the local HTTP exchange. For an explicitly requested live check, set `OPENAI_API_KEY` and `VERONA_OPENAI_TEST_MODEL` and run `cargo test -p verona-provider-openai --test client live_responses_smoke -- --ignored`.

## Cut and replay a Responses history

Responses matches each function output to an earlier call by its call ID. A cut may retain a completed round, drop the whole round, or replace its answers with entries that complete it. Parallel outputs can arrive in any order. Retaining an original entry keeps its encrypted reasoning available to the bound model. A copied entry keeps its ordinary content and omits bound reasoning. The engine uses the adapter recorded on the invocation when it validates scope changes. [Cut rules](src/cuts.rs) · [Data model](../../docs/spec/data-model.md#44-boundaries-and-provider-constraints)

## Media inputs

`OpenAiClient` uses each session's catalog for image and PDF inputs in messages and tool results. The adapter accepts both kinds for unknown models. An inline file's media type identifies images and PDFs even when a document carries a filename. Text documents become text parts, and a document URL or file ID keeps its usual wire form. Already frozen requests retain their original bytes after a catalog change. Azure and compatible Responses deployments use their own profiles. [OpenAI file inputs](https://developers.openai.com/api/docs/guides/file-inputs)

## Reasoning controls and replay

An original reasoning block from a completed Responses stream retains the provider's finalized item for stateless tool continuations. The next compatible request preserves its encrypted value, item identity, part order, status and extension fields. Existing recordings with canonical fields only still replay their encrypted content. Copies, other epochs and incompatible bindings follow the usual omission rules.

The client's model catalog controls reasoning support. `OpenAiClient::new` starts with the bundled snapshot, and `OpenAiClient::with_catalog` replaces it. The `verona` CLI passes each session's effective catalog, so a refreshed or resumed catalog decides reasoning support for requests as it does for role resolution. A model marked as nonreasoning receives neither encrypted history nor a reasoning request. Selecting active effort or a summary for that model produces a preparation error. A custom gateway model absent from the catalog can still use Responses reasoning controls. Supply a replacement catalog with `OpenAiClient::with_catalog` to describe that deployment. [OpenAI reasoning guide](https://developers.openai.com/api/docs/guides/reasoning)
