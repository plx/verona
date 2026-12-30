# Agent notes: verona-provider-cloud

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the Bedrock, Vertex and Azure transports, each behind its feature
  (`bedrock`, `vertex`, `azure`) and each an envelope around another
  crate's lowerer and decoder: Anthropic's for Bedrock and Vertex Claude,
  compat's `gemini` for Vertex Gemini, OpenAI's `lower_for` for Azure.
- Classify Claude errors as `verona-provider-anthropic` does. Reuse
  `is_prompt_too_long` in `crates/verona-provider-anthropic/src/error.rs`.
  Status fallbacks come from `verona-provider`.

## Rules

- SDK and gateway error text never reaches an `ErrorDetail` or a log; keep
  a fixed message with the status, request id and known codes.
- Vertex and Azure send through `verona_provider::http::HttpClient`; only
  Bedrock uses the AWS SDK's client.
- One inference request per dispatch: `Bedrock::from_config` turns off SDK
  retries, and retries belong to the caller.
- Bedrock and Vertex take only `Credentials::None`. Azure takes an API key
  or one SDK identity, never both. An adapter whose account can change
  behind the same endpoint has no `deployment_scope`.
- An envelope change bumps the adapter's own version prefix (`2-messages-`,
  `v1-messages-`); a wrapped lowerer's change shows in its embedded version.
- Lower Claude requests with the adapter's own catalog and
  `Route::PARTNER_OPERATED`. Refuse the `inline-tools` beta in the extras:
  neither Bedrock nor Google-managed Claude on Vertex accepts it.
- Check the final body of a Claude request against the platform's own size
  limit, and report that limit in `MediaLimits::inline_bytes`.
- Role params reach Bedrock and Vertex under the `anthropic` extras key,
  which `WireDialect::extras_key` names for their Messages dialect.

## Types

- Use `GcpProject` and `Location` for Vertex, `ResourceOrigin` and
  `DeploymentName` for Azure. Keep Azure's resource grammar on top of
  `HttpEndpoint<TlsOrLoopback>` in `crates/verona-provider-cloud/src/azure.rs`.

## Tests

- No workspace crate enables the features. Bazel builds this crate with
  those that `MODULE.bazel` lists for it, so add a new feature there.
- `bazel test //crates/verona-provider-cloud/...`
- `bazel build --config=lint //crates/verona-provider-cloud/...`
- Fixture and live runs: [Bedrock](../../docs/testing/bedrock.md),
  [Vertex](../../docs/testing/vertex.md),
  [Azure](../../docs/testing/azure.md).

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
