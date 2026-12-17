# Glossary: verona-provider-compat

Shared terms, including the four meanings of "provider", and the Types table
are in the [root glossary](../../GLOSSARY.md).

Words common to all adapters, such as lowering and extras key, are in the
[verona-provider glossary](../verona-provider/GLOSSARY.md).

## Terms

- **Provider name**: the `provider: &str` argument of `ChatClient::new`
  (`crates/verona-provider-compat/src/chat.rs`) and `OpenResponsesClient::new`
  (`crates/verona-provider-compat/src/responses.rs`). The host chooses it from
  ASCII letters, digits, `-`, `_` and `.`. It becomes the adapter id, so it is
  also the extras key, the quota scope and, for Open Responses, the binding
  namespace. Use one name per deployment. `OpenResponsesClient` refuses
  `openai` in any case.
- **Open Responses**: a server other than OpenAI that speaks the Responses
  API, reached through `OpenResponsesClient`, which lowers with `lower_for`
  and sends through `ResponsesTransport`
  (`crates/verona-provider-openai/src/client.rs`). A model id that looks like
  an OpenAI model gets no OpenAI extensions.
- **Feature**: `Feature` (`crates/verona-provider-compat/src/responses.rs`),
  optional functionality the host has verified for one exact, case-sensitive
  model id, set with `OpenResponsesClient::with_model`. A model given no
  features gets default `Capabilities`: text and function tools only.
- **Local server**: `LocalServer`
  (`crates/verona-provider-compat/src/chat/local.rs`): Ollama, llama.cpp, LM
  Studio or vLLM. `LocalServer::client` builds a loopback-only Chat
  Completions client with proxies and redirects off, and
  `LocalServer::discover` reads the server's model list. The type's doc calls
  the server kind a "dialect"; it is not a wire dialect.
- **Serving window**: `LocalModel.context_window`, the input and output tokens
  the server allocates, not the model's training window.
  `suggested_output_limit` reserves a quarter of it, at most 4,096 tokens.
- **Conversation**: `Conversation`
  (`crates/verona-provider-compat/src/responses/chain.rs`), one serial
  sequence of Responses calls on one deployment, model and credential, kept
  private to one session and epoch. `OpenResponsesClient::conversation` opens
  one only for a model with `Feature::WebSocket` or `Feature::Compaction`. The
  previous response id or compacted window it reuses never enters the journal
  (`crates/verona-provider-compat/src/responses/prepare.rs`).
- **Responses compaction**: `Compaction`
  (`crates/verona-provider-compat/src/responses/compact.rs`), the opaque
  window a server returns from `POST /responses/compact`. It is not the
  engine's context compaction (`crates/verona-context/src/compaction.rs`).
- **`PROVIDER` for Gemini**: `"google"`
  (`crates/verona-provider-compat/src/gemini.rs`). Gemini thought signatures
  are bound to it, also when Vertex serves the model. When the model sends a
  call without an id, Verona pairs it with its result by a local
  `verona-gemini:` key that it omits on replay.
