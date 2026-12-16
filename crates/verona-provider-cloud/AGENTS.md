# Agent notes: verona-provider-cloud

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the Bedrock, Vertex and Azure transports, each behind its feature
  (`bedrock`, `vertex`, `azure`) and each an envelope around another
  crate's lowerer and decoder: Anthropic's for Bedrock and Vertex Claude,
  compat's `gemini` for Vertex Gemini, OpenAI's `lower_for` for Azure.
- Claude errors classify as `verona-provider-anthropic` classifies them.
  Today `bedrock::error::classify` matches its own `"prompt is too long"`
  (#747), and Bedrock's and Vertex's status fallbacks differ from
  Anthropic's (#748).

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
- An envelope change bumps the adapter's own version prefix (`1-messages-`,
  `v1-messages-`); a wrapped lowerer's change shows in its embedded version.
- Role params reach Bedrock and Vertex under the `anthropic` extras key.
  Today `model_config` (`crates/verona-core/src/roles.rs`) writes them under
  the adapter id, which they reject (#731).

## Types

- Vertex project and location, and Azure resource and deployment, are
  plain `&str`s, so a swapped `Vertex::new` call compiles (#789).

## Tests

- No workspace crate enables the features, so `just ci` compiles none of
  the modules, and CI runs their tests but not clippy:
  - `cargo test -p verona-provider-cloud --all-features`
  - `cargo clippy -p verona-provider-cloud --all-features --all-targets -- -D warnings`
- Fixture and live runs: [Bedrock](../../docs/testing/bedrock.md),
  [Vertex](../../docs/testing/vertex.md),
  [Azure](../../docs/testing/azure.md).

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
