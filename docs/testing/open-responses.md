# Open Responses

The [compatibility adapter](../../crates/verona-provider-compat/src/responses.rs)
is a library client for stateless [Open Responses](https://www.openresponses.org/specification).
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
name when changing deployments. Provider-bound items are omitted on copy
or transfer. Phase labels have no canonical text field. For labeled
assistant history the client preserves the terminal event alongside the
visible text. A host can replay the original messages as provider-bound
opaque items in place of the corresponding text. See the
[round-trip tests](../../crates/verona-provider-compat/tests/open_responses.rs).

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
  official_http_acceptance -- --ignored --nocapture
```

At [the pinned revision](https://github.com/openresponses/openresponses/blob/dce9ddb91921427c2ba06901c7dfaf0cc7056799/src/lib/compliance-tests.ts)
all eight stateless cases passed. Seven exercised the client for simple
text, phase-tagged history, streaming, system input, a function call,
an image and multiple turns. The eighth validates an upstream phase
schema fixture locally. The seven WebSocket and two standalone compaction
cases were outside this run and are tracked in
[#586](https://github.com/plx/verona/issues/586). This run measures
protocol handling. Vendor availability and model quality remain untested.
