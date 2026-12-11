# OpenAI Responses request encoding

`verona_provider_openai::lower::lower` prepares the exact JSON bytes for a streaming, stateless Responses invocation. Its input is a provider-neutral `CanonicalRequest`. Lowering runs offline and returns the frozen bytes, their source map and transformation records. The adapter requests encrypted reasoning items with `store: false`. It replays an encrypted item only from an original entry whose binding permits the target model.

Sources map to JSON pointers in the encoded body. The first preamble instruction uses the top-level `instructions` field. Subsequent instruction blocks are separate system messages at the beginning of `input`. Calls and results are individual items linked by `call_id`, including when several results arrive in a different order. Ordinary message content stays grouped until an intervening call, result or reasoning item requires a new wire item.

Canonical controls own the model, history, tool definitions, tool choice, output limit and reasoning settings. The lowerer rejects conflicting extras. It accepts typed OpenAI extras such as `text`, `metadata`, and `prompt_cache_key`. Explicit cache placement and unavailable citation annotations are recorded in the transformations. [Responses request reference](https://developers.openai.com/api/reference/resources/responses/methods/create) · [Reasoning guide](https://developers.openai.com/api/docs/guides/reasoning)

## Decode a streamed response

Pass the response body’s byte stream and a cancellation token to `stream::StreamDecoder::into_stream`. It yields canonical events as text, citations, tool arguments and reasoning arrive. The adapter uses the final reasoning item’s encrypted payload for replay. Unknown events retain their native data. A failure after output begins carries a partial response, including usable output and usage delivered by the terminal failure frame. [Decoder and runnable example](src/stream.rs) · [OpenAI streaming guide](https://developers.openai.com/api/docs/guides/streaming-responses)
