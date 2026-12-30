# Local Chat Completions recordings

[exchanges.json](exchanges.json) reduces five published SSE traces to ordered
choice objects. The fixtures preserve role and content presence, missing IDs,
index and type fields, argument boundaries and finish reasons. The tests in
[profiles.rs](../../src/chat/tests/profiles.rs) supply stable synthetic
response and model identifiers, wrap the choices as SSE and append the
recorded `[DONE]` terminator. Each replay goes through a loopback server,
the configured adapter and Verona's response accumulator.

| Recording | Source | What the recording exercises |
| --- | --- | --- |
| `ollama` | [Ollama #10976](https://github.com/ollama/ollama/issues/10976) | The published excerpt omits repeated reasoning deltas. Its visible choices contain no public response text. |
| `llama-cpp` | [llama.cpp #25254](https://github.com/ggml-org/llama.cpp/issues/25254) | The first exchange splits an empty argument object across two deltas. |
| `lm-studio-single` | [LM Studio #723](https://github.com/lmstudio-ai/lmstudio-bug-tracker/issues/723) | Version 0.3.17 returns mixed text and a single call, ending with `stop`. |
| `lm-studio-pair` | [LM Studio #723](https://github.com/lmstudio-ai/lmstudio-bug-tracker/issues/723) | Version 0.3.16 returns two calls and an explicit `tool_calls` finish. |
| `vllm` | [vLLM #18412](https://github.com/vllm-project/vllm/issues/18412) | A repeated name, no call ID and a final empty argument delta accompany a plain stop. |

We dropped timing, fingerprints, log probabilities, unrelated exchanges and
other envelope metadata. We replaced identifiers, prose, reasoning and a city
name with fixture values. No trace reports usage. The discovery documents and
failure cases are synthetic. No model weights or running inference server are
required.

```sh
bazel test //crates/verona-provider-compat:unit_tests --test_arg=chat::tests::profiles
bazel test //crates/verona-cli:run_test --test_arg=chat::discovery
```
