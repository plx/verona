# Roles

Everything Verona asks a model to do names a role. The core agent runs as
`main`, a session title is written by `title`, a long conversation is
condensed by `compaction`, and so on. At runtime the harness resolves each
role to a provider, a model and settings, using the role's requirements, each
provider's preferences, the provider priority order and which providers have
working credentials.

There is no fixed list of roles. The built-in ones ship as data in
[`crates/verona-roles/defaults/roles.toml`](../crates/verona-roles/defaults/roles.toml),
which Verona reads as its lowest configuration layer. You can change any of
it, and add your own roles, in your user, project or local config file.

## Inspect models and roles

```sh
verona models list
verona models roles -C ./example
verona models resolve main --explain --json
```

`list` reads the active model catalog offline and requires no credentials. `roles` lists the merged role definitions and the model each role could use in a new headless run. `resolve` reports one choice and exits with code 1 if the role cannot be served. Add `--explain` to see the providers tried, reasons for skipping them, fallback roles, and the effective configuration layer for each preference. All three views support `--json`. Each one also says [which model catalog](#which-catalog-is-in-use) it used: on standard error, or under `catalog` with `--json`.

The role views use the same host credential sources, registered transports and model catalog as `verona run`. They make no model requests. A catalog entry can describe a provider whose transport is unavailable in the current build. Pass the same working directory and `-c KEY=VALUE` overrides as the run you want to inspect.

## Built-in roles

| Role | What it does | Requires | Falls back to |
| --- | --- | --- | --- |
| `main` | The core agent that drives a session. | tools | (none) |
| `child` | An agent running a delegated task in a child session. | tools | `main` |
| `compaction` | Condenses a long conversation into a summary. | 200,000-token context | `main` |
| `utility` | Small, quick jobs for a capable but cheap model. | (none) | `main` |
| `summarizer` | Summarizes a web page or a long tool output. | (none) | `utility` |
| `title` | Writes a short title for a session. | (none) | `utility` |
| `classifier` | Answers a narrow question, such as whether a command is safe. | (none) | `utility` |

The default provider order is `anthropic`, `openai`, then `google`. Each
provider names a strong model for `main`, a mid-sized model for `child` and
`compaction`, and a smaller model for the utility roles. The crate's tests
check every preference against the bundled model catalog.

Anthropic defaults to Claude Opus 5.6 for `main`, Claude Sonnet 5.6 for
`child` and `compaction`, and Claude Haiku 5.5 for utility work. Opus 5.6
[needs 30-day data retention](#data-retention). For an organization with zero
data retention, Verona can use Claude Opus 5.5 instead.

Google defaults to Gemini 4 Carbon for `main`, Gemini 4 Neon for `child` and
`compaction`, and Gemini 3.5 Flash-Lite for utility work. The CLI uses the
[native Gemini API](user-guide.md#run-a-prompt) when it can resolve a Google
credential. Use `GEMINI_API_KEY` or a host `[credentials.google]` setting.
Model listing and role inspection work without sending a prompt.

### Data retention

Some models need the provider to keep your data for a time. Anthropic's
[list](https://platform.claude.com/docs/en/manage-claude/api-and-data-retention#model-specific-data-retention-requirements),
read on 22 December 2026, names Claude Opus 5.6 and the Claude Fable and
Mythos models from version 5 on. They need 30-day data retention, unless
Anthropic has approved your organization to use them with zero data retention.
An API organization with standard retention already meets this and has nothing
to set.

If your organization has zero data retention, say so in your
[user configuration](configuration.md):

```toml
[providers.anthropic.data_policy]
retention = "zero"
```

Verona then chooses no Anthropic model that needs retention. With the built-in
preferences, `main` runs on Claude Opus 5.5 instead of Opus 5.6, at the same
`high` effort. The other Anthropic roles keep their models, which need none.

If Anthropic has approved your organization for a model, list it:

```toml
[providers.anthropic.data_policy]
retention = "zero"
zero_retention_models = ["claude-opus-5-6"]
```

Write each model's ID. An [alias](configuration.md#your-changes-to-the-model-catalog)
approves nothing.

**Other providers.** The setting works for every provider, but Verona has a
record only for Claude models. OpenAI and Google approve zero data retention
for a customer or a project, and neither publishes a rule for each model. With
`retention = "zero"`, Verona rules out a model without a record and says that
the catalog does not know. Once you have checked that the provider serves the
model to you without retention, add it to `zero_retention_models`. The records
are part of Verona, so neither `verona models refresh` nor
[your own changes to the catalog](configuration.md#your-changes-to-the-model-catalog)
change them.

**What a role uses instead.** If the policy rules out the model that a
provider prefers for a role, Verona uses the preference's `policy_substitute`
on the same provider, with the same effort and parameters. The built-in
preferences set one for `main` on Anthropic, Claude Opus 5.5, which stays in
effect if you change only the `model` of that role. You can set your own:

```toml
[providers.anthropic.roles.main]
model = "claude-fable-5-2"
policy_substitute = "claude-sonnet-5-6"
```

The substitute must meet the policy and the role's requirements too. If it
does not, or if there is none, Verona skips the provider as it does for a
missing key. A run fails if no provider is left. `--model` with a model that
the policy rules out is always an error.

`verona models resolve main --explain`, `verona doctor` and the error of a run
name the model, the time it needs and the setting that rules it out.

**Where to set it.** `retention` is `standard`, which rules out nothing and is
the default, or `zero`. Any other value is an error. Your user file, your
personal file for a project, `VERONA_*` variables and `-c` can set both keys.
For example, a personal file can set `standard` for a project that uses a
workspace with retention. The project file and the checkout-local file can
only make the policy stricter. If one of them allows a model that your own
settings rule out, Verona stops with an error that names the file and line. If
you cannot change the project file, set the key in your personal file, which
overrides it.

The policy states what your account has. It does not change what a provider
keeps. It covers the choice of a model, not a provider's features, which can
have retention rules of their own. A session keeps the policy and the models
that it recorded when it started, so start a new session after a change.

#### The error without a policy

If your organization has zero data retention and you set no policy, Anthropic
refuses each request to Opus 5.6. The run fails with this error:

```text
the provider must keep data to serve this model; a new session avoids such models when your user configuration sets providers.anthropic.data_policy.retention = "zero", unless providers.anthropic.data_policy.zero_retention_models lists them: invalid request: In order to access this model, your organization or workspace must have data retention enabled. (HTTP 400)
```

Verona does not try another model or provider after it. Set the policy, or
[turn on retention for your workspace](https://platform.claude.com/docs/en/manage-claude/api-and-data-retention#enable-30-day-retention-for-a-workspace),
which covers its requests to every model. For a Mythos model Anthropic answers
with a 404, which can also mean that you have no access to the model, so Verona
shows that error without the hint.

To use another model for `main` whatever the policy, name it in your user
configuration, or for one new session:

```sh
verona run -c providers.anthropic.roles.main.model=claude-opus-5-5 "Read README.md"
```

This keeps the role's `high` effort. `--model claude-opus-5-5` also selects the
model. Unless your configuration names that model for `main`, it sends no
effort, and Opus 5.5 then uses its own default, `medium`.

## Runtime provider health

If a provider exhausts its transport retries for an overload, quota, network or server error, Verona skips that registration when it next resolves a role. An account credit or spend-limit error switches providers immediately. So does an overload, rate limit, network or server error that the provider [asks clients not to retry](user-guide.md#provider-errors-and-retries). If that error has status 408 or 409, the role changes provider for that request only, and Verona does not skip the first provider afterward. A local rate-limit queue timeout also permits fallback. The cooldown lasts at least 30 seconds and honors a longer server retry delay. Each role keeps its usual requirements, order and hard model pins. A new session gets the system prompt for the model that can serve it when it starts, and keeps that prompt after a cooldown. If a cooldown leaves no such model, the session gets the prompt for the model that serves it afterward.

The failed transport attempt records the cause, originating session and invocation, and the earliest retry time. The next resolution trace explains why it skipped that provider. For a provider without a key, the trace names the sources that Verona checked, such as an environment variable, and never a key. A successful call after the cooldown records recovery. Shared registrations carry these observations between active sessions, and reopening a session restores observations for the same account and deployment. A replacement account or endpoint starts eligible. Adapters without a stable deployment identity share health only through their live registration. Request-specific errors and partial output keep their existing handling.

If cooldowns leave no provider for the role, the turn fails. Its error gives the reason for each provider, and the time in UTC when a cooldown ends.

A resumed session makes an exception for a network failure, because you may have fixed your network in the meantime. If cooldowns leave a role without a provider, the session calls the provider whose cooldown ends first. It does so only for a cooldown that a network failure started before you resumed the session. A provider that works still goes first. After any other failure, such as a rate limit, the cooldown lasts its full time, and so does every wait that a provider asked for.

If that call succeeds, the cooldown is over. If it fails, the turn ends with its error, and the provider starts a new cooldown. From then on, this session waits for every cooldown, until you resume it again. A session that stays open, as in `verona serve`, also waits for every cooldown, even if another client resumes it. The resolution trace first gives the reason why each provider was skipped, and then the steps that led to this one.

## Summarizing a web page

When `web_fetch` includes a nonblank `prompt` of up to 2,048 characters, Verona resolves `summarizer` after the authorized fetch succeeds. Run `verona models resolve summarizer --explain` to inspect the provider and model that would receive the page. Depending on your settings, this may be a different provider from `main`.

The request contains a fixed instruction, the question and the bounded page text. It has no tools or conversation history. The answer is limited to 1,024 output tokens or a smaller configured or model limit. A provider error, incomplete answer or tool proposal fails the operation without automatically fetching the page again.

The session records the request, role resolution and outcome, including a link to the fetch. Live and replayed client events show the invocation's token usage. Only the tool result can display its validated answer. The extra invocation counts against the same session budgets and iteration guard as a main turn. If a child session reaches its budget during the fetch, the parent receives the stop reason without any summary text. A fetch without a prompt uses no additional model invocation.

## How a role resolves

1. Providers are tried in priority order. A provider is skipped when it has
   no credentials, when it has no preference for the role, or when its
   preferred model does not meet the role's requirements. A model that your
   [data policy](#data-retention) rules out is replaced by the preference's
   substitute, or the provider is skipped.
2. If every provider is skipped, the role's fallback is tried the same way,
   keeping the original role's requirements. So `title` falls back to
   `utility`, then to `main`.
3. A session override can pin a role to one provider and model.

The built-in providers set no `default` preference on purpose: a default
would serve every role, so fallbacks would never be followed. A role you
define without provider preferences is therefore served through its
fallback.

## Overriding the defaults

Configuration tables merge key by key, so you only write what you change.

Use OpenAI first:

```toml
[providers.priority]
global = ["openai", "anthropic"]
```

Pick a different model for one role on one provider:

```toml
[providers.anthropic.roles.main]
model = "claude-fable-5-2"
effort = "xhigh"
```

Send one role to a particular provider first:

```toml
[providers.priority.roles]
classifier = ["openai", "anthropic"]
```

Define your own role. Without preferences of its own it runs on whatever
serves its fallback:

```toml
[roles.reviewer]
description = "Reviews a diff before it is committed."
requirements = { tools = true }
fallback = "main"

[providers.anthropic.roles.reviewer]
model = "claude-sonnet-5-5"
effort = "high"
```

A role definition takes `description`, `kind` (`llm` or `decision`),
`requirements` (`tools`, `vision`, `reasoning`, `min_context`), `fallback`
and default request `params`. A provider preference takes `model`, `effort`
(`none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`), `params` and
[`policy_substitute`](#data-retention). Inside the `providers` section,
`priority` is reserved for the priority order and is not a provider name. A
provider's table also takes a [`data_policy`](#data-retention).

`max_output_tokens`, `parallel_tool_calls` and `stop_sequences` set the
matching request options. Every other parameter, such as `temperature`, is
sent as a provider-specific request field. A transport that speaks
Anthropic Messages, including Claude on Amazon Bedrock and Vertex AI, reads
these fields from the `anthropic` namespace and sends them as top-level
Messages fields. Any other transport reads them under its own adapter ID:
`openai` for OpenAI, the provider name for a configured OpenAI-compatible
provider. OpenAI and OpenAI-compatible transports accept only the fields
they know and reject any other before sending the request. Gemini accepts
none.


## Decision roles

An [engine decision point](configuration.md#engine-decision-points) can
name a role of kind `decision`. Use host settings for both the point and
its roles. A checkout cannot redirect these consultations, so they follow the
[data policy](#data-retention) in host settings and not a stricter one in a
project file. Existing direct `backend` settings continue to work. Specify
just one of `role` or `backend`.

```toml
[decision.points.route]
policy_id = "pol_route.suggest@2"
policy = { mode = "cascade", threshold = 0.8 }
role = "route_choice"
prompt_version = "compare-v1"
timeout_ms = 4000
shadow = true

[roles.route_choice]
kind = "decision"
fallback = "route_advice"

[roles.route_advice]
kind = "llm"

[providers.priority.roles]
route_choice = ["subq", "rules"]
route_advice = ["anthropic"]

[providers.subq.roles.route_choice]
model = "subq-snap-1.3"

[providers.rules.roles.route_choice]
model = "rules"

[providers.anthropic.roles.route_advice]
model = "claude-haiku-4-5"
```

Library hosts can check the settings offline with
`verona_core::decisions::validate_config`. Build a registry with
`Registry::from_config` and the available decision backends. A backend
named `provider/model` registers that exact pair. The first slash separates
the two, so Jev uses provider `openrouter` and model `typesafe/jev-1.14`.
A name without a slash supplies both IDs. Use `Backend::Snap` for Snap's
transport evidence. Native backends keep their own transport settings.

To enable the language fallback, pass a populated `RoleProviders` as the
third argument of `Registry::from_config_with_roles`. The example tries
Snap, then the local rules backend. Only when neither can serve the role
does it try the language role. A failure or low-confidence response after
dispatch ends the consultation. The registry never resubmits a question
to another provider after seeing the answer.

Language advice sends the retained state and question to a registered
transport in one request, with no tools and at most 512 output tokens.
Use a local transport or one with static credentials. Refreshable accounts
require the normal agent loop. Provider-specific extra parameters and
parallel tool calls are unsupported here. Only enable the fallback for
data and spending the host permits. The model returns a JSON probability
array in label order. Its highest probability serves as uncalibrated
confidence. A malformed answer or unexpected tool call supplies no advice.
The request carries the role's `stop_sequences`, and an answer that ends on
one counts when the text before it is the whole array.

Each preparation records the requested role, selected role, backend,
provider, model and reasons for skipped candidates. A language fallback
also records its exact prepared request and the session-scoped registration
fingerprint where available. Keep these private session records protected.
Replay needs no credentials. If no provider can serve the role, the record
shows why and the caller receives no answer.

Tool proposals never go to a language fallback. The `approval_assessment`
role binding requires `shadow = true` and a decision-only fallback chain.
Use `mode = "assist"` for this observation. Existing rules and human approval
remain in charge even when the model is certain.

## Chat Completions providers

Use an API root that serves streaming [Chat Completions](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create/).
Verona appends `/chat/completions` and sends the configured model ID unchanged.
For a server you run locally, put the following in your **user configuration**
and substitute the actual model ID and limits. Use a distinct provider name
for each endpoint.

```toml
[chat_completions.lab]
base_url = "http://127.0.0.1:8080/v1"
auth = "none"
headers = { "X-App" = "Verona" }

[chat_completions.lab.models."company/demo:tag"]
context_window = 32768
output_limit = 4096
tools = true

[providers.priority]
global = ["lab"]

[providers.lab.roles.main]
model = "company/demo:tag"
params = { max_output_tokens = 2048, temperature = 0.25 }
```

Run `verona config validate`, then `verona models resolve main --explain`
and `verona doctor` to check the configuration offline. The example restricts
the provider list to `lab`. To send a real request, use `verona run "Read README.md"`.
A hosted endpoint may charge for the request.

For a service that requires a key, use HTTPS and omit `auth` to select
the default `bearer` mode. Save a key with `verona credentials add lab` or
name an environment variable in the host settings.

```toml
[credentials.lab]
env = ["LAB_API_KEY"]
```

A variable name must be non-empty and contain no `=` and no NUL byte. One
invalid name in the list rejects the configuration.

Only host settings can register an endpoint, set the authentication mode,
declare deployment headers or describe a model's limits. Project files can
express role preferences. Reserve `headers` for public metadata. Configuration
inspection shows these values. Verona supplies the authorization header at
dispatch and excludes deployment headers and credentials from the frozen body.
The `none` mode skips credential lookup for that provider.

A model already in the catalog needs no extra declaration. Explicit declarations
set the limits for new sessions and default to text with tools disabled. Set
`tools = true` only for models supporting function calls. The built-in main
role requires them. Reopening a session preserves its saved catalog.
`verona models list` includes these models. To give one a price, use
[`models.json`](configuration.md#your-changes-to-the-model-catalog).

This adapter supports a single streamed choice, text, function tools,
interleaved argument fragments and trailing usage. It requests
`stream_options.include_usage` and maps `max_output_tokens` to
`max_completion_tokens`. The server must finish the choice and send
`[DONE]`. Missing usage stays unknown. Explicit reasoning controls, native
media and provider-specific tools are outside this portable subset.

A chunk with a non-null `error` member or an SSE `error` event ends the
stream with an error. As with a rejected request, Verona recognizes
`context_length_exceeded`, `insufficient_quota` and
`billing_hard_limit_reached` in the error's `code` or `type`. The first
reports a request too long for the context window. The others count as
account credit or spend-limit errors for
[runtime provider health](#runtime-provider-health). Verona does not retry
these three. Other error chunks and events count as server errors. The
provider's message stays out of the reported error.

### Local server profiles

Read serving metadata before setting the limits of a local model. Supply the
actual loopback address and port of the server. For example, to list
Ollama's running models, run

```sh
verona models discover --server ollama --base-url http://127.0.0.1:11434/v1 --json
```

Discovery makes explicit metadata requests with a five-second timeout and a
1 MiB response limit per request. It sends no credentials, does not load a
model and leaves the configuration and catalog alone. Both discovery and
profiled chat use loopback HTTP(S) endpoints ending in `/v1`, bypass proxies
and refuse redirects. `localhost` selects IPv4. Check the server's own
settings before sending a prompt. A local server can forward requests.
An invalid [provider endpoint](configuration.md#provider-endpoints) in
`--base-url` exits with code 2 before discovery. The error names the flag
and the failed rule and omits the submitted URL.
If a metadata request fails, the error says why, such as `connection refused`
or `HTTP 404 Not Found`, and leaves out the URL and the text of the server.

| Profile | Example port | Discovery and serving window |
| --- | --- | --- |
| `ollama` | 11434 | [Running models](https://docs.ollama.com/api/ps) with `context_length`. Rows marked as remote are excluded. |
| `llama-cpp` | 8080 | [Model list and server properties](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md). A single model uses the slot's `n_ctx`. A router listing several models gives no per-model window. |
| `lm-studio` | 1234 | [Local LLMs](https://lmstudio.ai/docs/developer/rest/list) with each loaded instance's ID and context length. Idle models have a key and an unknown window. |
| `vllm` | 8000 | [Served model IDs](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/openai/models/serving.py) and `max_model_len`. |

Set `profile = "ollama"` (or the matching name above) alongside `base_url`
in the host configuration. Copy the returned ID into both model settings.
If the window is unknown, check the server's allocated length. A training
maximum may exceed it. Here is a complete example for a tool-capable model
served as `local-demo`.

```toml
[chat_completions.desk]
profile = "ollama"
base_url = "http://127.0.0.1:11434/v1"
auth = "none"

[chat_completions.desk.models.local-demo]
context_window = 8192
tools = true

[providers.priority]
global = ["desk"]

[providers.desk.roles.main]
model = "local-demo"
params = { max_output_tokens = 512 }
```

For a profiled model, omitting `output_limit` reserves a quarter of the
window for output, with a minimum of one token and a maximum of 4,096.
Set `output_limit` when you know the server's actual limit. It must leave
room for input. Set `max_output_tokens` at or below that reservation to cap
generation and let the context manager budget for a smaller response. The
vLLM profile uses `max_completion_tokens`. The others use `max_tokens`.

When a new session starts on a profiled model declared with at most 16,384
tokens, Verona keeps `read`, the editing policy and lifecycle tools inline.
It makes `glob`, `grep`, `list`, `shell`, `view_image`, `web_fetch`, `write`
and MCP tools available through [tool search](user-guide.md#find-and-load-deferred-tools).
The same permissions apply after a load. Resuming preserves the original
tool selection. Even this smaller preamble needs room for project instructions
and the active conversation. If the first request cannot fit, shorten the
instructions or allocate a larger serving window. All this also holds for a
session that a client starts [on such a model](protocol.md).

For a new [child session](user-guide.md#delegate-to-a-child-session), the
window of its own model counts, not the window of its parent's model. If its
agent profile lists tools, the prompt describes only the tools on the list. On
such a small window, Verona holds back the same tools as above. If one of them
is on the list, the child also gets `tool_search` and `call_tool`, even if the
list leaves these two out. It can load only the tools on the list. For example,
a child with `tools: [read, grep]` starts with `read`, `tool_search` and
`call_tool`, and can load `grep`.

A subagent for Claude Code can deny `tool_search` or `call_tool` in its
[`disallowedTools`](../crates/verona-commands/README.md#claude-code-compatibility).
Verona never adds a denied tool. Such a subagent and the children that it
starts can't load tools, so Verona holds nothing back from them. They start
with every tool that they may use. On a small window, the first request may
then not fit.

A profile can derive a missing call ID from a stable response ID and a call
index. Ollama also accepts a single complete call without an index. LM Studio
and vLLM can finish a tool turn with `stop` when all structured calls contain
complete argument objects of at most 256 KiB each. Text alone never creates
a tool call. [Recorded exchange coverage](../crates/verona-provider-compat/tests/local/README.md)

## Provider rate limits

Anthropic Messages, OpenAI Responses, Chat Completions and Google Gemini calls in the same Verona process share an admission queue for each provider, URL origin, and credential. On a fresh key, one call discovers the server's quotas before other sessions proceed. Quota headers on successful responses and status errors update request and token budgets. A retry delay on an HTTP 429 or 503 also applies to subsequent calls sharing that credential.

Admission reserves input tokens using the byte-count heuristic and output tokens using the request's output cap. An omitted output cap reserves 1,024 tokens. A call that exceeds a token bucket's full capacity returns a local rate-limit error immediately. The default queue wait is 30 seconds, including time spent behind other sessions. Cancelling a queued call releases its position. The error reaches the client before sending the request.

Engine embedders can share a `RateLimits` registry using `HttpClient::with_rate_limits` to set local requests-per-minute and tokens-per-minute ceilings and the maximum queue wait.

## Reported token costs

Engine clients can call `SessionReader::usage()` to read the provider’s recorded token counts, including a partial response saved on failure. Each invocation keeps its requested role, selected provider, and responding model. The frozen request supplies the model when the response omits it. In async code, call it as `reader.offload(SessionReader::usage).await`, because it replays the session.

Use `InvocationUsage::cost_usd`, `SessionUsage::total`, or `SessionUsage::by_role` with the catalog that the session recorded. Pass `RunOutcome::invocations` to `SessionUsage::for_invocations` to price one run within a session. These estimates use the catalog’s USD base prices per million tokens for uncached input, cache reads, cache writes, and output. Output includes reasoning. The catalog covers token charges only.

A missing model, a missing price for a used category, or a missing input or output count leaves the cost unknown. A group that contains an unknown invocation also has an unknown cost. Its reported token counts remain available. An explicitly free price produces a known zero. Every catalog price must be a finite number that is not negative: a catalog, an override file or a stored session catalog that holds any other price fails to load, instead of leaving that model's cost unknown.

## Refresh the model catalog

`verona models refresh` retrieves the public models.dev feed, validates it and atomically replaces the model catalog in Verona’s cache. It prints the content digest and model count of the catalog that it saved, without your [own changes](configuration.md#your-changes-to-the-model-catalog). Pass `--json` for machine-readable output or `--source URL` for a models.dev-compatible mirror. The mirror may redirect to another address, because the download sends no key. If the command saves a catalog but cannot write the result to standard output, it exits with code 1, and the error says that the catalog is saved.

To schedule refreshes, invoke `verona models refresh --if-older-than 86400` from a periodic job. A fresh, valid cache avoids the download, unless it is older than the bundled catalog. Failed downloads and invalid feeds leave the previous catalog in place. Model listing, role resolution, diagnostics and headless runs read the cache offline, or use [the bundled catalog](#which-catalog-is-in-use). The OpenAI transport checks reasoning support against the same catalog. A model that a refresh marks as reasoning gets encrypted reasoning history and accepts effort and summary settings in the next session. A model that a refresh marks as nonreasoning gets neither. The Anthropic transport checks image and PDF input against the same catalog, along with the request-wide limit on images and PDF pages: 600 each for a model whose context window is at least 1,000,000 tokens, and 100 otherwise.

Native OpenAI Responses and Google Gemini check image and PDF inputs against the session catalog for attachments and function results. The bundled catalog lists PDF input for `gpt-4o-mini`. It lists images and omits PDFs for `gpt-5` and `gemma-4-31b-it`. For those two models Verona rejects a PDF attachment before dispatch and sends extracted text for a PDF returned by a tool. A text document stays text.

An inline image returned as a named file follows the same rules as other tool images. A text-only model sees a notice and a later image-capable model can still use the original file. OpenAI checks inline files by media type and leaves document URLs and uploaded file references to the provider.

When a model is absent from the catalog, OpenAI keeps support for reasoning, images and PDFs. Gemini keeps support for inline images and untitled PDFs. Compatible Responses deployments, Azure and Vertex have their own media settings.

The refresh skips upstream placeholder models with unusable token limits and rejects an empty replacement. It also rejects a feed in which any model, including one it would skip, has a negative price.

Each new session stores its effective catalog as an immutable project object and records that object’s reference in its starting loop configuration. Resuming restores the original catalog for that session. Usage reports price each session from its recorded version, even after a refresh. Older sessions that predate versioning use the prices of [the catalog in use](#which-catalog-is-in-use).

### Which catalog is in use

A new session uses the saved catalog, which the last `verona models refresh` downloaded, unless the catalog bundled with Verona is newer. An upgrade can therefore bring new models without another refresh. Verona compares the time of the saved file with the time the bundled data last changed. It also uses the bundled catalog if the saved one is missing or damaged. The models of your `chat_completions` deployments and then your [own changes](configuration.md#your-changes-to-the-model-catalog) in `models.json` apply on top of either.

When Verona passes over an older or damaged saved catalog, `verona doctor` shows a warning, and `verona models list`, `roles` and `resolve` say so too. The file stays in place until the next refresh replaces it. It is `model-catalog/models-dev.json` in the cache directory that `verona doctor` prints. With `--json`, those three `verona models` commands set `catalog.source` to `bundled` or `cached`, `catalog.passed_over` to the reason or `null`, and `catalog.overrides` to what `models.json` changes or `null`.

These three commands read your settings. If a setting that the command needs is invalid, or `VERONA_HOME` is a relative path, it prints the error and exits with code 1. `list` does not check the role and provider preferences, so use `roles` for those. With `--json`, the error is JSON on standard output. If Verona has no [home directory](configuration.md#environment-and-storage) and `VERONA_HOME` is not set, `verona models list` lists the bundled catalog, and the other two report the error.

The bundled catalog has fewer models than a refreshed one. If you configured a model that only a refreshed catalog has, run `verona models refresh` after each upgrade. Until then, a role with that model uses the next provider that can serve the role. If none can, the run fails, and the error suggests the refresh. The error suggests it too when the saved catalog is in use and lacks the role's model. If your `models.json` removes the model, the error says that instead.

### Children of a resumed session

A new [child session](user-guide.md#delegate-to-a-child-session) is a new session, even when a resumed session starts it. It takes its model and [data policy](#data-retention) from your current configuration, looks the model up in the current catalog and records that catalog. After an upgrade, the children of an older session can therefore use the new default models. The resumed session keeps its own model and catalog, and so does each child that it started before.

A child also inherits the models that were chosen for a role in its parent, with `--model` or by a client. If the choice was an [alias](configuration.md#your-changes-to-the-model-catalog), the child gets the model that the alias has in its parent's catalog, even if the alias belongs to another model by now. If the current catalog lacks such a model, a child in that role fails when the role has requirements, as `main` and `child` do. The resumed session itself still runs on the model. A new session with that `--model` would fail too. `verona models refresh` may add the model if its provider still offers it.
