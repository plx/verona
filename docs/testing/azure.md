# OpenAI Responses on Azure

Enable the `azure` feature of `verona-provider-cloud` to use the library
adapter. The feature is off by default. CLI provider registration is
separate.

## Replay locally

```sh
cargo test --locked -p verona-provider-cloud --features azure
```

The [synthetic exchange](../../crates/verona-provider-cloud/tests/azure/exchange.json)
pairs a request with streaming Responses events. A loopback server accepts
the exact prepared bytes. The tests exercise both API key authentication
and the Azure SDK developer chain, whose command runner supplies a fixture
token. No signed-in accounts, Azure CLI binaries or live deployments are
required. Tests check cancellation, rate limits, interrupted streams, token
usage and which reasoning data can be replayed after reopening the history.

## Configure a deployment

Check an HTTPS resource origin such as `https://example.openai.azure.com`
or `https://example.services.ai.azure.com` with `ResourceOrigin::new`. It
rejects credentials, paths, queries, fragments, ports and other hosts.
The client adds
[`/openai/v1/responses`](https://learn.microsoft.com/en-us/azure/foundry/openai/api-version-lifecycle)
and streams requests with `store: false`. Numeric loopback HTTP is also
available for local tests. Use only synthetic credentials there.

Azure takes a [deployment name](https://learn.microsoft.com/en-us/azure/developer/ai/how-to/switching-endpoints)
in the `model` field. Use that same name when building the client and the
canonical request. `DeploymentName::new` accepts ASCII letters, digits,
underscores, periods and hyphens. The response can identify a different
model snapshot. The provider ID includes the resource and deployment, so
the next request can reuse bound reasoning only within that deployment.
Use the ID returned by `client.info()` for provider-specific options and
the provider field on uploaded file handles. The adapter reports the
Responses wire dialect, so the engine puts role parameters such as
`temperature` under that ID and builds each request with the Responses
conversation rules. Each invocation records that dialect, so scope tools
and compaction apply the same rules when they work from an Azure
invocation, including after the session is reopened. An invocation
recorded before invocations carried a dialect still gets the Messages
rules. Handles from another resource or deployment are rejected during
preparation. The transport also supports
[remote images and PDF documents](https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/responses)
for models that accept those inputs.

```rust
use tokio_util::sync::CancellationToken;
use verona_content::item::{Item, Role};
use verona_provider::{
    adapter::{Credentials, ProviderAdapter},
    request::{CanonicalRequest, RequestItem},
};
use verona_provider_cloud::azure::{Azure, DeploymentName, ResourceOrigin};

let origin = ResourceOrigin::new("https://example.openai.azure.com")?;
let client = Azure::new(origin, DeploymentName::new("team-chat")?)?
    .with_developer_identity()?;
let mut request = CanonicalRequest::new("team-chat");
request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
let prepared = client.lower(&request)?;
let events = client.stream(prepared, Credentials::None, CancellationToken::new());
```

Enable `with_reasoning(true)` when the deployment supports reasoning
controls and encrypted reasoning history. It defaults to off because a
deployment name can refer to different model families.

## Choose one authentication method

- For local development, `with_developer_identity()` uses the
  [Azure Identity developer chain](https://github.com/Azure/azure-sdk-for-rust/blob/02db90bf72e046b27a6ee01f3040bda2d5791c07/sdk/identity/azure_identity/src/developer_tools_credential.rs#L37-L45).
  For a managed identity or another SDK credential, call
  `with_credential(credential)` instead. Pass `Credentials::None` at dispatch.
  Each request asks the credential for the `https://ai.azure.com/.default`
  scope. Cancellation can interrupt this wait.
- For a resource key, omit the identity methods and pass
  `Credentials::ApiKey(secret)` at dispatch. The v1 Responses endpoint accepts
  [bearer authorization for both keys and tokens](https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/model-router-apis).

The transport attaches credentials only when sending. The frozen request
and its source map remain independent of authentication.
