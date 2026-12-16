# Review notes: verona-provider-cloud

Apply the [root checklist](../../REVIEW.md) first. These items cover the
Bedrock, Vertex and Azure transports.

- Every module sits behind a feature (`bedrock`, `vertex`, `azure`) that no
  workspace crate enables, so `just ci` compiles none of them, and CI runs
  their tests (on Linux) but not clippy or rustdoc. The PR runs
  `cargo test -p verona-provider-cloud --all-features` and
  `cargo clippy -p verona-provider-cloud --all-features --all-targets`
  with `-- -D warnings`.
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
  the `ADAPTER_VERSION` they embed.
- Role params reach Bedrock and Vertex under the extras key the Messages
  lowerer reads, `anthropic`. Today `model_config`
  (`crates/verona-core/src/roles.rs`) writes them under the adapter id,
  which `prepare` in both rejects, and Azure gets the Messages cut rules
  ({{KEY:wire-dialect}}).
- A Claude error classifies as the Anthropic adapter classifies it. Today
  Bedrock matches its own `"prompt is too long"` literal and Vertex the
  exported `PROMPT_TOO_LONG` ({{KEY:anthropic-error-classes}}), and their
  status fallbacks differ ({{KEY:status-mapping}}).
