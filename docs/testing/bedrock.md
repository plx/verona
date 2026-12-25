# Claude on Amazon Bedrock

The `bedrock` Cargo feature on `verona-provider-cloud` enables a library
adapter for Claude Messages. It is off by default. Callers use
`ProviderAdapter` and the official AWS SDK for Rust. Enabling the feature
does not register a CLI account.

## Local replay

The tests use a loopback server, synthetic credentials and a
[recorded Messages exchange](../../crates/verona-provider-cloud/tests/bedrock/messages.json).
They require no AWS account.

```sh
cargo test --locked -p verona-catalog --lib bedrock
cargo test --locked -p verona-provider-cloud --features bedrock
```

The fixture wraps each JSON event in a Smithy event stream frame. The tests
check the signed HTTP request, exact prepared bytes, response content, token
counts, cancellation, partial results, error classification and retry count.

## Connect the library

Enable the feature in the calling crate, and add the other crates that the
example below uses. For a Verona workspace member, use the workspace
dependencies.

```toml
[dependencies]
futures = { workspace = true }
tokio-util = { workspace = true }
verona-content = { workspace = true }
verona-provider = { workspace = true }
verona-provider-cloud = { workspace = true, features = ["bedrock"] }
```

The following example calls a live model and may incur charges. Use a
profile that is enabled for the account and region. See the
[AWS model cards](https://docs.aws.amazon.com/bedrock/latest/userguide/models-supported.html)
and [Claude inference profile IDs](https://platform.claude.com/docs/en/build-with-claude/claude-on-amazon-bedrock).

```rust
use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use verona_content::item::{Item, Role};
use verona_provider::{
    adapter::{Credentials, ProviderAdapter},
    request::{CanonicalRequest, RequestItem},
};
use verona_provider_cloud::bedrock::Bedrock;

let client = Bedrock::load().await;
let mut request = CanonicalRequest::new("us.anthropic.claude-sonnet-4-6");
request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
let prepared = client.lower(&request)?;
let mut events = client.stream(prepared, Credentials::None, CancellationToken::new());
while let Some(event) = events.next().await {
    let event = event?;
    // Handle the canonical provider event.
}
```

`Bedrock::load` uses the SDK's
[default credential chain](https://docs.aws.amazon.com/sdk-for-rust/latest/dg/credproviders.html)
and region configuration. `Bedrock::from_config` accepts an existing
`aws_sdk_bedrockruntime::Config`. Supply `Credentials::None` so that only the
SDK handles authentication. The SDK signs the prepared request at dispatch.
The adapter disables SDK retries. Each retry decision belongs to the caller.
A rate limit or overload error carries the delay that the response names in
[`x-amz-retry-after`](https://docs.aws.amazon.com/sdkref/latest/guide/feature-retry-behavior.html#server-directed-retry-timing)
(milliseconds), `retry-after-ms` or `Retry-After` (seconds or a date), in
that order. The adapter does not limit the delay. `Bedrock::with_clock`
replaces the clock that it measures a date against.

`verona_catalog::bedrock::claude` maps a catalog name such as
`claude-opus-4-6` to the foundation ID `anthropic.claude-opus-4-6-v1`. Some
models require an explicit inference profile. The adapter preserves the
supplied prefix and never opts into cross-region routing automatically.
Use the `anthropic` extras namespace for Messages options, including the
`betas` array. The adapter reports the Messages wire dialect, so the engine
puts role parameters such as `temperature` there too. Extras under
`bedrock` are rejected. The adapter places the version and beta flags in
the request body, passes the deployment in the operation path and uses
[InvokeModelWithResponseStream](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_InvokeModelWithResponseStream.html).
It accepts inline images, rejects document blocks and limits the encoded
body to 25,000,000 bytes. Account or model restrictions can be tighter.

Which models accept images comes from the bundled model catalog. Pass a
host's own catalog, such as a refreshed one, to `Bedrock::with_catalog`. It
does not add a model to the ones that `verona_catalog::bedrock::claude`
accepts.

Loaded tools use the portable `call_tool` manual, because Bedrock does not
accept the
[`inline-tools` beta](https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages).
Ordinary mid-conversation system messages remain available on supported
models. Preparation rejects that beta in `betas`.
