# Open Responses

The [compatibility adapter](../../crates/verona-provider-compat/src/responses.rs)
is a library client for [Open Responses](https://www.openresponses.org/specification).
Use a unique provider name for each deployment and the server's API root,
including its version prefix. The client appends `/responses`. The CLI's
Chat Completions configuration uses a different wire format.

```rust
use verona_provider_compat::responses::{Feature, OpenResponsesClient};

let lab = OpenResponsesClient::new("lab", "http://127.0.0.1:8080/v1")?
    .with_model("vision-model", [Feature::Images]);
```

Use `ProviderAdapter::lower` to inspect the bytes and source map, then
`ProviderAdapter::stream` with runtime credentials and a cancellation token.
Send the full history each time. The client requests SSE and sets
`store: false`. It accepts a runtime bearer token, an API key sent as a
bearer token, or anonymous access. Use HTTPS for remote endpoints.

Text and function tools are the baseline. Register optional capabilities
by exact model ID. `Images` and `Documents` allow URL or inline inputs and
tool results. The portable profile rejects provider file IDs.
`ParallelTools` enables explicit parallel tool requests. `Reasoning`
requests encrypted reasoning for replay, so first verify that a deployment
supports that field as well as the chosen effort and summary.

A provider name scopes extras, limits and native replay. Use a different
name when changing deployments. The client reports the Responses wire
dialect, so the engine builds each request with the Responses conversation
rules, as it does for OpenAI. Provider-bound items are omitted on copy
or transfer. Text keeps the `phase` label of its message, and later requests
send it back to the same provider name. A different provider gets the text
alone. For labeled assistant history the client also passes on the terminal
event. A host can replay the original messages as provider-bound opaque
items in place of the corresponding text. See the
[round-trip tests](../../crates/verona-provider-compat/tests/open_responses.rs).

## Sequential calls from Rust

The regular adapter still sends full-history HTTP requests. Enable
`Feature::WebSocket` and `Feature::Compaction` independently for a model
whose deployment supports the corresponding endpoint. Use a separate
`Conversation` for each session, epoch and credential. It can send one
turn at a time. WebSocket upgrades and HTTP requests share the deployment
and credential's rate limits. Quota headers on an accepted upgrade and
`Retry-After` on a 429 or 503 apply to subsequent calls on either transport.

```rust
use futures::TryStreamExt;
use tokio_util::sync::CancellationToken;
use verona_content::item::{Item, Role};
use verona_provider::{
    adapter::Credentials,
    event::ResponseAccumulator,
    request::{CanonicalRequest, RequestItem},
};
use verona_provider_compat::responses::{Feature, OpenResponsesClient};

let client = OpenResponsesClient::new("local", "http://127.0.0.1:8080/v1")?
    .with_model("chat", [Feature::WebSocket, Feature::Compaction]);
let mut conversation = client.conversation("chat", Credentials::None)?;
let mut history = CanonicalRequest::new("chat");
history.items.push(RequestItem::new("q1", Item::text(Role::User, "Count to two.")));

let turn = conversation.turn(&history, "a1")?;
// Inspect turn.lowered() here for the exact message and its source map.
let mut events = turn.stream(CancellationToken::new());
let mut reply = ResponseAccumulator::new();
while let Some(event) = events.try_next().await? {
    reply.apply(&event)?;
}
drop(events);
history.items.push(RequestItem::new("a1", Item::assistant(reply.finish().blocks)));
history.items.push(RequestItem::new("q2", Item::text(Role::User, "Continue.")));
let second = conversation.turn(&history, "a2")?;
```

Reserve a unique source for the answer, then keep its original blocks in
the canonical history. Drain through the end of each stream. On the same
connection a matching prefix lets the client send `previous_response_id`
and only the new input. It validates the complete tool round before
sending a result. The frozen message maps the replaced sources to the
response ID and shifts new input pointers to their actual wire positions.

For standalone compaction call
`conversation.compact(&history)?.send(CancellationToken::new()).await?`
between turns. The request sends full input, the model, instructions and
an optional `prompt_cache_key`. It clears the old connection. The client
bounds the reply at 16 MiB, retains the opaque window in memory and sends
it in the next matching turn without a previous response ID. The receipt
provides the compaction ID, request ID, usage and returned items. Treat
these items as private provider data. Keep the original history intact.

A changed preamble or prefix, copied history or a new conversation uses
full input. Cancelling, dropping an in-flight stream or a failed
continuation discards the cached state. There is no automatic resend.
After `previous_response_not_found` or `websocket_connection_limit_reached`,
decide whether to retry from the original history. A partial stream
may already contain output. Use `disconnect()` for an explicit reset.
After restart a new process needs only canonical history and configuration.

## Endpoint differences

These are documented capabilities for the five implementations in
[the adapter roadmap](https://github.com/plx/verona/issues/11), checked
on 2026-12-12. Verify the selected model and server version before enabling
a feature. A blank in upstream documentation gives no evidence of support.
The local tests below use no vendor accounts.

| Implementation | Documented behavior | Deployment check |
| --- | --- | --- |
| [OpenRouter](https://openrouter.ai/docs/api/reference/responses/overview) | Stateless history, streaming, [function tools](https://openrouter.ai/docs/api/reference/responses/tool-calling) including parallel calls, reasoning and hosted web search | Check the routed model. Hosted tools require a provider-specific adapter. |
| [Ollama](https://docs.ollama.com/api/openai-compatibility) | Stateless history, streaming, function tools and reasoning summaries for thinking models | No continuation with `previous_response_id`. Summary support alone does not establish encrypted replay. |
| [llama.cpp server](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md) | Responses conversion, separate input-token counting and server-specific `extra_params` | Verify streaming, tool template and media on the loaded model. The shared client omits server-specific sampler controls. |
| [LM Studio](https://lmstudio.ai/docs/developer/openai-compat/responses) | Streaming, reasoning effort, previous-response state and optional remote MCP | Leave remote MCP disabled for this client. Pass the full history even when server state is available. |
| [vLLM](https://docs.vllm.ai/en/latest/serving/online_serving/) | Responses for text generation, retrieval and cancellation endpoints, [streaming metrics](https://docs.vllm.ai/en/latest/features/per_request_metrics/) | Verify model and tool parser. Local cancellation drops the stream without a separate server cancellation request. |

## Reproduce the acceptance run

The [upstream tester](https://www.openresponses.org/compliance) targets
servers. The [loopback bridge](../../crates/verona-provider-compat/tests/open_responses/acceptance.ts)
passes its requests through the Rust client, checks the actual POST with
the upstream generated request schema, and compares roles, content,
phases and function definitions. A deterministic local model returns SSE.
The bridge checks the decoded text or call and arguments before returning
the result to the original validators. The outer endpoint also formats
non-streaming replies for the tester. Verona always consumes SSE here.

With Bun 1.3.14 and Git installed, run from the workspace root. The
checkout and dependency install require network access once. The test
itself uses loopback, synthetic data and a dummy bearer value.

```sh
export OPEN_RESPONSES_SOURCE="$(mktemp -d)"
git clone https://github.com/openresponses/openresponses.git "$OPEN_RESPONSES_SOURCE"
git -C "$OPEN_RESPONSES_SOURCE" checkout --detach dce9ddb91921427c2ba06901c7dfaf0cc7056799
(cd "$OPEN_RESPONSES_SOURCE" && bun install --ignore-scripts --frozen-lockfile)
cargo test --locked -p verona-provider-compat --test open_responses \
  official_ -- --ignored --nocapture --test-threads=1
```

At [the pinned revision](https://github.com/openresponses/openresponses/blob/dce9ddb91921427c2ba06901c7dfaf0cc7056799/src/lib/compliance-tests.ts)
all eight stateless cases passed. Seven exercised the client for simple
text, phase-tagged history, streaming, system input, a function call,
an image and multiple turns. The eighth validates an upstream phase
schema fixture locally.

The [stateful fixture](../../crates/verona-provider-compat/tests/open_responses/state/server.ts)
runs the nine remaining server cases with the original validators. Each
case then drives the public Rust client against the same loopback server
and checks the actual requests. The server sends deterministic events and
keeps at most one response per live socket. These results establish local
protocol behavior. They give no evidence of vendor availability or model
quality.

| Upstream case | Local result | Verona behavior |
| --- | --- | --- |
| `websocket-response` | Passed | Parsed creation and completion on one upgraded connection. |
| `websocket-sequential-responses` | Passed | Two independent requests shared a socket. |
| `websocket-continuation` | Passed | The next message carried the previous ID and only new input. |
| `websocket-previous-response-not-found` | Passed | The server rejected an invented ID. Verona received the same error on a previously valid ID, then sent full history on explicit retry. |
| `websocket-failed-continuation-evicts-cache` | Passed | The server evicted the ID on a bad tool result. Verona rejected the unmatched result locally and discarded the chain on a server rejection of a valid request. |
| `websocket-reconnect-store-false-recovery` | Passed | The upstream client probed the lost ID. Verona skipped that probe and sent full input on reconnect. |
| `websocket-compact-new-chain` | Passed | The returned window preceded the new message, with no previous ID. |
| `compact-response` | Passed | A standalone request included the prompt cache key and returned a compaction item. |
| `compact-missing-model` | Passed | The fixture returned 422 to the upstream client. Verona refused the missing model before dispatch. |

The regular [offline tests](../../crates/verona-provider-compat/tests/open_responses/state.rs)
also run the client in a fresh process with only serialized canonical
history and an empty server. Run them without Bun by omitting the test
filter and the arguments after it.
