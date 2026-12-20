# Review notes: verona-provider-openai

Apply the [root checklist](../../REVIEW.md) and the
[shared provider checks](../verona-provider/REVIEW.md) first. These items
cover the Responses lowerer, transport and decoder, which Azure and Open
Responses also use.

- A change that lowers any canonical request to different bytes bumps the
  version in `adapter_info` (`src/lower.rs`). Azure builds its version from
  it, but Open Responses reports a fixed `open-responses-v1`
  (`crates/verona-provider-compat/src/responses.rs`), so the PR bumps that
  too. The insta snapshots in `src/lower/snapshots/` show the change.
  ([spec 13.2](../../docs/spec/data-model.md#132-lowering-contract))
- Every lowered body is stateless and streaming: `store: false`,
  `stream: true` and the whole history. Encrypted reasoning replays only
  from an original item whose binding this adapter id and model can read.
  `Azure::open` (`crates/verona-provider-cloud/src/azure.rs`) refuses a
  body without `stream: true` and `store: false`.
  ([spec 4.5](../../docs/spec/data-model.md#45-provider-bound-content))
- `lower_for` and `ResponsesTransport` also serve Azure and Open Responses.
  What only the built-in OpenAI adapter may send, such as native client
  tool search and the `openai-beta` header, is never sent for them. The PR
  runs `cargo test -p verona-provider-cloud --all-features`, which
  `just ci` does not.
- `classify` (`src/error.rs`) is the one classifier for HTTP and stream errors,
  and it drops the message of an authentication error, whose body can echo the
  credential. Today its status fallbacks differ from the other adapters'
  (#748).
- The decoder assigns block indices itself: a Responses `output_index` or
  `content_index` is never used as one. An event it does not map passes
  through as `ProviderEvent::Passthrough`. ([GLOSSARY.md](GLOSSARY.md))
- Media types are compared through `verona_types::MediaType`, without regard
  to case or parameters, and the request carries the recorded text. A
  recorded type that does not validate matches nothing.
- Native image and PDF checks agree with `OpenAiClient::capabilities`
  for user inputs and function outputs. Check inline image files as images,
  including titled documents. Apply the PDF check only to an inline PDF.
  Preserve text, untyped document references, the fallback
  for unknown models and the caller's policy in `lower_for`.
- The request's output cap reaches its 32-bit wire field only through
  `max_output_tokens` (`src/lower.rs`), which returns
  `Rejection::TokensOutOfRange` for a count that does not fit. No `as` cast
  truncates it. (#773, [GLOSSARY.md](../../GLOSSARY.md#tokens))
