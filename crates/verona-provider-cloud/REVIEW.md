# Review notes: verona-provider-cloud

Apply the [root checklist](../../REVIEW.md) and the
[shared provider checks](../verona-provider/REVIEW.md) first. These items
cover the Bedrock, Vertex and Azure transports.

- Every module sits behind a feature (`bedrock`, `vertex`, `azure`) that no
  workspace crate enables. `just ci` runs clippy and rustdoc on them with
  every feature but not their tests, which CI runs on Linux. The PR runs
  `cargo test -p verona-provider-cloud --all-features`.
- SDK and gateway error text never reaches `ErrorDetail` or a log: AWS
  diagnostics can hold request headers, inputs and credentials, Azure
  token errors can hold process output, and a gateway body can quote the
  request. Each path keeps a fixed message with the status, request id and
  known codes (`classify` in `src/bedrock/error.rs`, `Azure::open`, `http`
  in `src/vertex/protocol.rs`).
- Bedrock and Vertex send at most one inference request per dispatch
  (`Bedrock::from_config` turns off SDK retries); retries belong to the
  caller.
- Bedrock and Vertex take only `Credentials::None`, since their SDKs sign.
  Azure takes an API key or one SDK identity, never both. An adapter whose
  account can change behind the same endpoint has no `deployment_scope`:
  Bedrock, Vertex, and Azure with an SDK identity.
- A change to the envelope in `src/bedrock/messages.rs` or
  `src/vertex/protocol.rs` bumps that adapter's own version prefix
  (`1-messages-`, `v1-messages-`). A change in a lowerer they wrap changes
  its embedded version. Vertex uses `gemini::LOWER_REQUEST_VERSION` for
  the Google profile in `gemini::lower_request`.
- Role params reach Bedrock and Vertex under the extras key the Messages
  lowerer reads, `anthropic`: each adapter's `dialect` names the format its
  lowerer speaks for the model, and Vertex answers per publisher. Each
  invocation records that dialect, and replay applies its cut rules.
- A Claude error classifies as the Anthropic adapter classifies it.
  Bedrock and Vertex use Anthropic's
  [`is_prompt_too_long`](../verona-provider-anthropic/src/error.rs), and all
  three take the shared default for a status that nothing else explains.
