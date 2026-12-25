# Claude and Gemini on Vertex AI

Enable the `vertex` feature on `verona-provider-cloud`. The
[Vertex client](../../crates/verona-provider-cloud/src/vertex.rs) implements
`ProviderAdapter` for library hosts. It leaves CLI defaults unchanged.

## Configure the host

1. Pick a Google Cloud project and [location](https://cloud.google.com/vertex-ai/generative-ai/docs/learn/locations)
   where the desired publisher model is available. Verify model access,
   permissions and account terms before sending inference requests.
2. Configure [Application Default Credentials](https://cloud.google.com/docs/authentication/application-default-credentials)
   on the trusted host. Keep credential files outside project workspaces.
3. Check the project ID or numeric project number with `GcpProject::new`
   and the location with `Location::new`, then create
   `Vertex::new(&project, &location)`. The two have distinct types, so
   swapped arguments do not compile. For an existing
   [Google SDK credential provider](https://docs.rs/google-cloud-auth/1.19.0/google_cloud_auth/credentials/struct.Credentials.html)
   and custom HTTP settings use `Vertex::with_credentials`. Only the public
   Google Cloud service is supported. A regional location stays regional.
   Choose `global` explicitly for the global service. The `us` and `eu`
   multi-regions select their respective Google endpoints. Which Claude
   models accept images and documents comes from the bundled model catalog.
   Pass a host's own catalog, such as a refreshed one, to
   `Vertex::with_catalog`. Gemini models do not use it.
4. Prepare a canonical request with a bare publisher model ID. Store the
   lowered request together with the selected project, location and model
   configuration. At dispatch pass `Credentials::None`. The SDK supplies
   bearer authorization and any quota project outside the recorded body.
   Per-request API keys and bearer tokens are rejected.

| Model family | Streaming operation | Request and history |
| --- | --- | --- |
| `claude-…`, including dated `@YYYYMMDD` IDs | [Messages on Vertex](https://platform.claude.com/docs/en/build-with-claude/claude-on-vertex-ai) via `streamRawPredict` | The URL names the model. The body carries `anthropic_version` and `stream: true`. Use the usual `anthropic` extras for supported beta flags and other Messages fields. |
| `gemini-…` | [GenerateContent](https://cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/projects.locations.publishers.models/streamGenerateContent) via `streamGenerateContent?alt=sse` | Google native parts carry calls, results and thought signatures. Replaying a copied answer or switching models omits bound signatures. |

On [Google-managed Claude](https://platform.claude.com/docs/en/build-with-claude/claude-models-on-google-cloud/google-managed),
send inline media. Preparation rejects remote image and document URLs and
Files API references, including inside tool results. Loaded tools use the
portable `call_tool` manual. Ordinary mid-conversation system messages
remain available on supported models. Preparation rejects the
[`inline-tools` beta](https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages)
in `betas`.

Preparation also applies two limits of this platform to Claude requests. The
encoded body can have at most 30,000,000 bytes, because the
[documented limit](https://platform.claude.com/docs/en/api/overview#request-size-limits)
is 30 MB. In a request with more than 20 image and document blocks together,
no image side can exceed
[3,000 pixels](https://platform.claude.com/docs/en/build-with-claude/vision#request-limits).
On the Claude API, only the images count toward those 20.

The adapter selects a protocol from the ID and reports it as its wire
dialect for that model: Messages for Claude and Gemini for Gemini. The
engine therefore puts role parameters such as `temperature` under the
`anthropic` extras for a Claude model. Gemini models accept no extras, and
extras under `vertex` are rejected. This does not establish model
availability in any region. Keep canonical history, including original
bindings, across turns. The transport limits credential lookup to 30
seconds and sends at most one inference request without following redirects.
A cancelled or interrupted stream can contain partial output. Decide how to
handle it before any retry.

## Reproduce the offline checks

```sh
cargo test --locked -p verona-provider-cloud --features vertex
```

The [synthetic event fixtures](../../crates/verona-provider-cloud/src/vertex/fixtures)
replay a tool request followed by a final answer for each publisher. The
tests compare HTTP body bytes to the frozen input, check source pointers
and usage and exercise interrupted responses, cancellation and errors.
A separate process discovers a synthetic ADC file through the real SDK.
Both its token endpoint and inference server are on loopback. These checks
require no Google account and do not measure live model behavior.
