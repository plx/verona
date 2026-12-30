# Configuration reference

Verona merges configuration from lowest to highest precedence.

1. Built-in defaults.
2. The user configuration file.
3. The tracked project file, `.verona/config.toml`.
4. Your personal configuration for this project, stored outside the checkout and shared by its worktrees.
5. The checkout-local file, `.verona/config.local.toml`.
6. Configuration from `VERONA_*` environment variables.
7. Command-line overrides.

Tables merge recursively by key. For other values, including arrays, the value from the higher layer wins. Missing files are skipped. The loader records which layer set each value. Unknown top-level keys produce warnings and remain available to callers. `verona run`, `verona sessions resume` and `verona serve` [log these warnings](user-guide.md#understand-startup-warnings) too. A known section must be a TOML table. Some sections are [host-only](#host-only-sections).

## Stored provider credentials

If a `credentials` setting has the wrong type, `verona config validate` reports the key and source without printing the rejected value. `verona doctor` does the same for [each setting that a session reads when it starts](user-guide.md#diagnose-a-setup).

Run `verona credentials add openai` to enter a key at a hidden terminal prompt. The command also accepts a key from piped standard input. Use `verona credentials list` to see provider names and `verona credentials remove openai` to delete an entry. A credential name has 1 to 120 ASCII letters, digits, dots, underscores or hyphens and starts with a letter or digit; `add`, `remove` and `login` reject any other name as a usage error, and a provider whose name breaks the rule, such as `openai/compat`, never reads a stored credential or OAuth grant. An explicit override, an environment variable, a configured file and a configured helper take precedence over the stored credential, in that order.

If `add`, `remove` or `login` makes its change but cannot write the result to standard output, it exits with code 1, and the error says what it saved or removed.

Each Verona home selects its store when you first add a credential. macOS uses Keychain Services. Linux uses Secret Service. On a headless Linux host without a session bus or an available Secret Service, Verona reports that it saved the credential in a private file. That directory uses mode `0700` and its records use mode `0600`. If the Secret Service is there but fails, for example because the session bus closes the connection, the command fails and selects no store. The home keeps using its selected backend when reopened.

A Rust host that supplies an API key or bearer token directly must use a
nonblank `verona_types::secret::Secret`. For an Anthropic proxy that adds
its own credentials, pass `Credentials::None`.

## OAuth sign-in

Leave the browser sign-in command running while you follow its link.
Verona waits up to five minutes for the browser to return to the local
callback. On macOS and Linux, it waits up to one second at a time for
the next part of the browser's request within that deadline.

Register Verona as a public client with your service. For browser sign-in, use a registration that accepts a loopback redirect on a dynamic port and the path `/oauth/callback`. Supply the endpoints published by your service and any requested scopes.

Use HTTPS for OAuth endpoints. HTTP is accepted only on
[loopback](#provider-endpoints), including `localhost`. URLs may include
a query but cannot carry a user name, password or fragment. Invalid
`--authorization-url`, `--device-url` and `--token-url` values exit with
code 2. The error names the flag and omits the URL.

```sh
verona credentials login SERVICE --client-id CLIENT_ID --authorization-url AUTHORIZATION_URL --token-url TOKEN_URL --scope SCOPE
verona credentials login SERVICE --client-id CLIENT_ID --device-url DEVICE_AUTHORIZATION_URL --token-url TOKEN_URL
```

The browser command prints an authorization link. The device command prints a verification link and user code. Both save the resulting grant in the native OS keychain under the service name. Verona resolves the grant after explicit keys, environment, file, helper, and stored API-key sources. Provider requests use the OAuth bearer token and refresh it before expiry when the service supplies a refresh token. Concurrent refreshes for one service share an account lock. Use `verona credentials list` to see names and `verona credentials remove SERVICE` to remove that service’s stored key and OAuth grant. If the key is removed but the grant cannot be, for example because the keychain is locked, the error says so.

If a sign-in cannot reach the service, the error ends with the reason, such
as `connection refused`. A device sign-in that you declined or that expired
says so. The error leaves out the endpoint's URL and the service's answer.

While a device sign-in waits for you, Verona asks the `--token-url` endpoint
for the grant. If that endpoint cannot be reached or is busy, Verona says why
on standard error and asks again until the code expires, because a short
failure can pass. If the last request before the code expired failed, the
error gives that reason and does not mention the expiry. If the service sends
too large a response, the sign-in ends at once. Between two requests, Verona
never waits less than the service asks for. If the service states no pause, or
a pause of 0, Verona waits at least 5 seconds. After each request that times
out, it waits longer than before. When the code expires, the sign-in ends,
even in the middle of a pause.

Embedded hosts can also authorize a remote MCP server with its approved OAuth issuer and resource. Verona reuses the resource’s native-keychain grant across connections and invokes the host’s browser presenter when the server requests sign-in. [Connecting a remote MCP server with OAuth](../crates/verona-tools/README.md#remote-servers-with-oauth)

## Inspecting configuration

Run `verona config show` for the merged TOML. To see which file, environment variable or command-line override supplied a value, use `verona config explain permissions.default_mode`. A table key lists the sources of its individual values. Lower-precedence sources appear in override order. Quote a dotted TOML segment for keys that contain a literal period, for example `verona config explain 'roles."my.role"'`.

`verona config validate` checks roles, provider preferences, decision rules, permission rule examples, credential source settings, enabled hooks, the configured after-edit command, question defaults and timeouts, and budgets. It prints warnings for unknown sections, for host-only sections in project or checkout-local files and for `session_end` hooks that the CLI cannot run yet, and exits with status 1 when a configuration check fails. Its section warnings name each file and line, which the [startup log](user-guide.md#understand-startup-warnings) leaves out. These commands read local settings without invoking hooks, credential helpers or provider requests.

All three accept `-C DIR`, repeated `-c KEY=VALUE` overrides, and `--json`. KEY is a TOML dotted key, as in a configuration file. Quote a segment that contains spaces, dots or `=`, for example `-c 'providers.anthropic.roles."my role".model=claude-sonnet-5-5'`. The value is everything after the `=` that ends the key. An argument that is not `KEY=VALUE` is a usage error, which leaves the argument out. For an [unknown key](#unknown-keys) set with `-c`, the message from `validate` names the key and the `flags` layer without the value. An error about a wrong value can quote it. `[decision]`, `[lsp]`, `[providers]` and `[roles]` have a table that takes any value, such as `params`, which can hold a token. A command or URL in `[hooks]` can hold one too. When a value in one of these sections has the wrong type or form, the error names the key, where it was set and what was expected there, without the value. JSON represents TOML dates and nonfinite floats as strings. Show and explain display values supplied in configuration, including values in custom sections.

A file in a checkout can hold characters that control a terminal or change
the direction of the text around them. These commands, `verona doctor` and
configuration errors show such a character as an escape, for example
`\u001B`. The output of `show` is still TOML with the same values, and
`--json` output still holds the original values. [Other commands do the
same](user-guide.md#text-that-could-control-your-terminal).

### Unknown keys

Verona never uses a key that it does not know. `verona config validate`
reports one in the settings that apply to this checkout, in most sections
with the layer, the file and the line:

| Where the unknown key is | Result |
| --- | --- |
| The top level, `[checks]`, `[prompt_cache]`, or `[mcp]` next to its `servers` table | A warning |
| Any other section, or `[mcp]` without a `servers` table | An error |

It does not report a key in settings that have no effect, such as a profile
that is not selected, a disabled MCP server or the hooks of an untrusted
checkout.

An unknown key in `[permissions]` also stops `verona run`,
`verona sessions resume` and each session that `verona serve` opens. A
misspelled `deny` or `ask` list would otherwise leave the session with
fewer restrictions than you wrote. This applies to every layer, including
the files of an untrusted checkout, because those can restrict tool calls.

```text
verona run: /work/app/.verona/config.toml:2:1 (project layer): key `permissions.denny`: unknown key, expected one of `rules`, `deny`, `ask`, `allow`, `default_mode`, `approval_timeout_ms`, `skill_grants`
```

Correct or remove the key in the file that the error names. You can still
use `verona config show` and `verona config explain` to inspect it.

### What validation leaves until runtime

Validation checks the settings that apply to this checkout and platform.
For example, it skips a disabled MCP server's URL. Turning off hosted web
search still leaves a configured SearXNG endpoint active.

A successful check does not verify credentials, contact a provider,
negotiate an MCP connection or start a language server. It checks the
configuration of hooks and after-edit commands without running them.
The CLI probes the configured sandbox worker at session startup. Use
`verona doctor` for credential and local setup diagnostics.

## Named profiles and live changes

Define a named profile alongside ordinary settings in a TOML file. Each layer applies its selected profile after its ordinary keys. Higher-priority layers still override lower ones, and a profile's values retain the authority of the file that supplied them.

```toml
[providers.anthropic.roles.main]
effort = "medium"

[profiles.careful.providers.anthropic.roles.main]
effort = "high"
```

Select a profile for a command with `-c profile=careful`, or set `VERONA_PROFILE=careful` for the commands in a shell. The flag takes precedence. An unknown profile produces an error. The error names the profile if the name has only letters, digits, spaces, `-`, `_` and `.`. Any other value can be a table with a missing brace, so the error says where it was set and leaves it out. Profile names match exactly. A TOML quoted key lets a name contain a dot. Unselected declarations stay outside effective values and session configuration snapshots.

```sh
verona config explain providers.anthropic.roles.main.effort -c profile=careful
VERONA_PROFILE=careful verona config watch --json
```

The watcher prints a ready event and then a JSON line with two sorted lists. `keys` lists changes in the selected layers, including host settings shadowed by a project file. `effective_keys` identifies changes in the merged values or their winning layers. Arrays count as one key. It samples the configured file paths every 250 ms, including files created or atomically replaced after startup. It waits for two matching samples before reporting a change or an error, so a file briefly emptied during a rewrite can produce no event. If a program empties the file and takes longer to fill it, the watcher first reports the empty file: its keys as changed, or an error for an unknown profile if no other file defines the selected one. It then compares the finished edit with the last valid configuration, as after any other error or change.

If a settled edit is malformed, the watcher reports the diagnostic once and keeps the last valid configuration. A different diagnostic or a valid snapshot allows the same error to be reported again. A valid edit produces a change event when its keys differ from the last valid snapshot. Press Ctrl-C to stop.

Library clients can use `verona_config::watch::ConfigWatcher` to receive the same updates through `wait_for_change()`. Clients that need an immediate sample can call `poll()`. To refresh an existing engine session, pass the watcher's current configuration to `Session::apply_config` at a session-writing boundary. The engine journals the refresh so the session can replay the settings it actually used.

## Built-in sections

<!-- BEGIN generated configuration sections -->

| TOML section | Owning crate | Layers | Purpose |
| --- | --- | --- | --- |
| `[roles]` | `verona-roles` | All | Role definitions and per-role preferences. |
| `[providers]` | `verona-roles` | All | Provider settings, per-provider role preferences and provider priority. |
| `[permissions]` | `verona-permissions` | All | Permission rules, modes and approvals. |
| `[login_environment]` | `verona-exec` | Host only | Host-approved login shell and toolchain paths for trusted Unix sessions. |
| `[ask_user]` | `verona-tools-session` | Host only | Default numbered answer and interactive question timeout. |
| `[checks]` | `verona-core` | Host and trusted checkout | Check commands to run after file edits. |
| `[hooks]` | `verona-hooks` | Host and trusted checkout | Lifecycle handlers and their execution limits. |
| `[decision]` | `verona-decision` | All | Configured rules for answering typed decision questions. |
| `[lsp]` | `verona-lsp` | Host and trusted checkout | Language server commands and file detection. |
| `[instructions]` | `verona-instructions` | All | Instruction file precedence, nested directories and external imports. |
| `[visibility]` | `verona-tools-fs` | All | Ignore files that keep paths away from the model. |
| `[checkpoints]` | `verona-checkpoint` | All | Ignore files that keep paths out of file checkpoints. |
| `[editing]` | `verona-tools-patch` | All | Per-model selection of patch or exact-replace editing. |
| `[budgets]` | `verona-core` | Host only | Cumulative token, cost, elapsed time and invocation limits for sessions, scopes and child sessions. |
| `[prompt_cache]` | `verona-provider-anthropic` | All | Cache lifetime for Anthropic prompt breakpoints. |
| `[chat_completions]` | `verona-provider-compat` | Host only | Chat Completions deployments, headers and model limits. |
| `[web_search]` | `verona-tools-web` | Host only | Host permission for provider search and an optional SearXNG endpoint. |
| `[mcp]` | `verona-mcp` | Host and trusted checkout | MCP server transports, enablement and tool filters. |
| `[sandbox]` | `verona-sandbox` | Host only | Shell confinement: the worker path, network domain rules and the write retry directory. |
| `[credentials]` | `verona-credentials` | Host only | API key sources for each provider: environment variables, files and helper commands. |

<!-- END generated configuration sections -->

For role definitions, model names and provider priority examples, see the [model roles guide](roles.md).
To tell Verona that your organization has zero data retention with a provider, see [Data retention](roles.md#data-retention).
For custom servers, see [Chat Completions providers](roles.md#chat-completions-providers).

The [language-server registry](../crates/verona-lsp/README.md#registry-and-lifecycle) documents host server commands, extension detection, and optional installation. Set `lsp.diagnostics.mode` to `auto` for a notice after an edit or `on_request` to expose the `lsp_diagnostics` tool. The default is `off`. Like server commands, `[lsp.diagnostics]` comes from host settings and, once you [trust the checkout](#workspace-trust), from its project settings too.

Set `lsp.tools = true` in host settings to enable [symbol queries](../crates/verona-lsp/README.md#symbol-queries) in new sessions. This is independent of diagnostic mode and defaults to false. Project settings cannot enable it.

For `code_actions`, Verona includes diagnostics that overlap the selected symbol and skips adjacent ranges. Point diagnostics count from the symbol's start up to its exclusive end. Symbol previews and edit diagnostics both show one-based lines and UTF-16 columns.

### Ignore files

Two settings list the ignore files that Verona reads. An ignore file holds
patterns in `.gitignore` syntax.

```toml
[visibility]
ignore_files = [".veronaignore"]

[checkpoints]
ignore_files = [".veronaignore"]
```

- `visibility.ignore_files` hides paths from the model.
  [Keep the agent away from files](user-guide.md#keep-the-agent-away-from-files)
  describes what the tools do. The files apply in every directory.
- `checkpoints.ignore_files` keeps paths out of file checkpoints, so a restore
  leaves them alone. Only the files at the workspace root apply. Library hosts
  that [take checkpoints](../crates/verona-checkpoint/README.md#what-gets-captured)
  use this list. The `verona` command takes none yet.

These are the defaults, so one `.veronaignore` serves both. To separate them,
name different files. To share patterns, name a file in both lists. For
example, list `build/cache/` in a `.checkpointignore` file to keep a build cache
out of checkpoints and leave it visible to the model:

```toml
[checkpoints]
ignore_files = [".veronaignore", ".checkpointignore"]
```

Each file on a list counts by itself. A path is excluded when any one of them
excludes it, so a pattern such as `!secrets/` in one file does not bring back
what another file excludes.

An excluded directory excludes everything in it, as in Git, and a later `!`
pattern brings none of it back. With `secrets/` and `!*.md`, `secrets/notes.md`
stays excluded. To bring some files back, exclude what is in the directory and
not the directory: `secrets/*` and `!secrets/*.md`.

Braces have two readings, and each one excludes files. `{a,b}.env` excludes
`a.env` and `b.env`. It also excludes a file with the name `{a,b}.env`, which is
the only one that the pattern names in Git. To exclude that file alone, put a
backslash before each brace: `\{a,b\}.env`. A brace without a partner, as in
`key{`, stands for itself.

A `!` pattern brings a file back only when the file is not excluded in either
reading. With `*.md` and `!{a,b}.md`, `a.md` stays excluded, as in Git. Write
`!a.md` and `!b.md` instead. With `*.{pem,key}` and `!public.{pem,key}`,
`public.pem` comes back.

A few rarer patterns have two readings as well, because Verona used to read them
in another way than Git: a class with a backslash, such as `[\]]`, a class with a
name and a range, such as `[[:digit:]-a]`, a class without its end, such as `[a`,
and `**` next to other text or a third `*`, such as `logs**/old` or `***/old`.
Where letter case is ignored, so has a capital letter alone in a class or after a
backslash: Git matches nothing with `[B]` or `\B`. With all of these, too, a file
is excluded when either reading excludes it.

On macOS and Windows, the patterns in the files that either list names ignore
letter case, as [protected paths](platforms.md#platform-dependent-behavior) do.
`secrets/` then excludes `SECRETS/key.txt`, and `!Public.pem` brings back
`public.pem`. A letter such as `é` is the same whether it is one character or
an `e` with an accent after it. Elsewhere case counts, unless the ignore file
is in a directory that ignores case, such as one on a mounted Windows drive.
For the paths that the model names, the name on the disk counts too, in case
the disk takes yet another spelling for it.

A file checkpoint from an earlier version can hold files that are excluded now.
For those versions, case always counted, a `!` pattern could bring back a file in
an excluded directory, or Git's reading of a pattern did not count. A restore
[leaves such files alone](../crates/verona-checkpoint/README.md#restoring-files).

An ignore file that is there but cannot be read, or that has an invalid
pattern, is an error and is never passed over. The tools then
[refuse the paths it could hide](user-guide.md#keep-the-agent-away-from-files),
and taking a checkpoint fails.

Your own settings replace a list, and `[]` turns it off. That covers the user
file, your personal file for the project, `VERONA_*` variables and `-c`. The
project file and the checkout-local file can only add to it, and need no
[trust](#workspace-trust) for that. A setting still counts only against the
layers below it, so to drop a file that a project adds, set the list in your
personal file for that project. `verona config show` and
`verona config explain` print the value of the highest layer that sets the key,
not the combined list.

A name is one plain file name of at most 64 ASCII letters, digits, `.`, `_`
and `-`, without a directory. Each setting lists at most 16 names.

### Provider endpoints

Anthropic Messages, OpenAI Responses, Open Responses, Chat Completions,
Gemini, local model discovery and OTLP trace export require a URL with an
explicit host after `http://` or `https://`. Omit user names, passwords,
queries and fragments. A missing host, as in `http:///x`, is rejected.

Gemini requires HTTPS except on loopback. A **loopback** host is an IPv4
address in `127.0.0.0/8` (including `127.0.0.2`), IPv6 `[::1]`, or the
name `localhost` in any ASCII letter case. Verona checks the host without
resolving DNS. [Local model profiles](roles.md#chat-completions-providers)
require loopback even for HTTPS and connect to `127.0.0.1` for `localhost`.
The Azure adapter accepts HTTP only on a loopback IP literal.

Use the final address of a model provider. Verona follows no redirect from
it, because the next host could get your key and your conversation.
A base URL that redirects, for example from `http://` to `https://`, fails
with an error that names the status, such as `HTTP 307`. Verona does not
retry it. If a gateway or a sign-in page on your network redirects, fix that
first. [Trace export](user-guide.md#export-session-traces) needs the
collector's final address too.

An invalid `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL` or `GEMINI_BASE_URL`
makes that provider unavailable. Verona can still choose the next provider
in the role's priority order. Run `verona models resolve main --explain`
to see which variable failed. A `chat_completions` entry that Verona cannot
use, for example because of its `base_url`, a reserved header or a model's
limits, is a host configuration error. `verona config validate` and `verona
doctor` name the key and where it is set. These diagnostics omit the supplied
URL and header values.

### Proxies

Verona sends its own requests through the proxy that these variables name.
If both spellings of a name are set, the upper-case one counts.

| Variable | Used for |
| --- | --- |
| `HTTPS_PROXY`, `https_proxy` | `https` addresses |
| `HTTP_PROXY`, `http_proxy` | `http` addresses |
| `ALL_PROXY`, `all_proxy` | Addresses whose own variable names no proxy |
| `NO_PROXY`, `no_proxy` | A comma-separated list of hosts, domains and IP ranges to reach directly |

A proxy's address starts with `http://` or `https://`, for example
`http://proxy.example:3128`, or with the scheme of a [SOCKS
proxy](#socks-proxies). It can include a user name and a password. In these,
write `@` as `%40`, `/` as `%2F`, `?` as `%3F`, `#` as `%23` and `%` as `%25`. An
address without a scheme gets `http://`. An empty value counts as unset, but an
empty upper-case variable still hides the lower-case one. On macOS, the proxies
in the system settings apply to `http` and `https` if the variable is unset.

If one of the first three variables holds something else, such as
`socks9://proxy.example`, `http://[bad` or a password with a plain `@`, Verona
does not connect past the proxy. Every request from a client that uses these
variables fails before anything is sent. The error names the variable. It
leaves out the value, which can hold a password:

```text
verona run: invalid request: cannot read a proxy address in `HTTPS_PROXY`; correct the value or unset the variable
```

This also stops requests to the hosts in `NO_PROXY`. Verona only complains
about a variable that can matter. A lower-case name does not while the
upper-case one is set, and `ALL_PROXY` does not while the other two both name a
proxy. `verona doctor` reports the variable in its `proxy` check.

Some clients always connect directly: [HTTP hooks](#lifecycle-hooks),
`chat_completions` entries with a local `profile`, `verona models discover` and
the filter for a [sandboxed command's
network access](user-guide.md#allow-a-domain-for-one-shell-command). They
ignore these variables and keep working. If `REQUEST_METHOD` is set, as it is
in a CGI script, Verona uses none of these variables.
[Source](../crates/verona-provider/src/http/proxy.rs)

#### SOCKS proxies

Each of the first three variables can name a SOCKS proxy, for example
`HTTPS_PROXY=socks5h://proxy.example:1080`. The scheme says who looks up the
name of the server that Verona connects to:

| Scheme | Who looks up the name | User name and password |
| --- | --- | --- |
| `socks5h://` | The proxy | Sent to the proxy |
| `socks5://` | Verona, on your machine | Sent to the proxy |
| `socks4a://` | The proxy | Ignored |
| `socks4://` | Verona, on your machine | Ignored |

Use `socks5h` if your machine cannot look up public names, or if your name
server must not see them. When Verona looks a name up, it gives the proxy only
the first address. With `socks4` the request fails if that is an IPv6 address.

Always give the port. Without one, Verona uses port 80, not the usual 1080.
SOCKS does not encrypt the user name and the password on the way to the proxy.
A request to an `https` address is still encrypted up to the server.
[Source](../crates/verona-provider/tests/socks_proxies.rs)

### Host-only sections

Verona reads a host-only section from host settings only: the built-in defaults, the user file, your personal configuration for the project, `VERONA_*` variables and command-line overrides. The tracked project file and the checkout-local file cannot set these sections, even in a trusted checkout. If either file sets one, Verona ignores it there and warns once for each file and section, naming the file. `verona config validate` and `verona doctor` show the warning. `verona run`, `verona sessions resume` and `verona serve` [log it](user-guide.md#understand-startup-warnings) with only the section and the layer. Move the section to your user or personal configuration file.

```text
Warning: /work/app/.verona/config.toml:3:2 (project layer): host-only section [sandbox] is ignored in the project file; set it in the user or personal configuration file
```

Other sections can still take individual keys from host settings only, without a warning, such as `lsp.tools`, `instructions.external_imports` and `[decision.shadow]`. For `providers.<name>.data_policy`, the project and checkout-local files can only make the [policy](roles.md#data-retention) stricter, and a looser value there is an error.

### Offline checks for shell access and web search

`verona config validate` and `verona doctor` check the host's `[sandbox]`
settings against the working directory. An enabled sandbox requires an
absolute `sandbox.worker` path to a file outside the workspace. At
session startup the CLI runs the worker to check OS support. If that probe fails,
startup stops.

On Unix, when the sandbox is off, validation and startup both read
`[login_environment]`. Its `timeout_ms` must be in range even if capture
is off. A sandboxed session skips that section, as do non-Unix hosts.
Validation never launches a login shell.

Validation also checks the host's `[web_search]` settings without contacting
a provider or search server. Search stays off unless the host enables
hosted search or supplies a `searxng_url`. A valid URL says nothing about
server availability.

## Workspace trust

### MCP servers

Use a nonempty server name made of ASCII letters, digits, underscores
and hyphens. An underscore cannot come first or last. Two consecutive
underscores separate the parts of a qualified tool name, so they cannot
appear in the server name. For example, `team-notes_1` is valid and
`team.notes` is invalid.

Verona checks `mcp.servers.<name>.url` when it loads an enabled HTTP
server. Supply an HTTP or HTTPS URL without a user name or password.
Queries and fragments are allowed. A rejected URL reports the setting,
the file and line where it is set, and the failed rule, without printing
the value. Any other invalid field of a server is reported the same way. For
a server in `.mcp.json` or Claude's state file, the error names the file and
not the line.

If Verona cannot reach an HTTP server, the error gives the scheme, host and
port of its URL and the cause, such as a refused connection. A failed start
also names the server. The error leaves out the path, the query and the
fragment, because some services put a token there. For the same reason it
gives the status of a failed HTTP response but not its text. A server can still repeat its URL in
its own results and error messages, so avoid a token in the URL:

- A `url` declaration has no setting for a header or a token.
- If the service has a stdio server, use `command` and give it the token in
  an environment variable. The server inherits the environment that Verona
  starts with, except the variables that Verona removes. The `env` table can
  also set the variable, but the token is then in the configuration file.
- An embedded host can connect to a server that uses
  [OAuth](../crates/verona-tools/README.md#remote-servers-with-oauth). Verona
  then keeps the grant in the system keychain.

Declare a server under `mcp.servers.<name>` in Verona configuration. A stdio declaration takes `command`, an argument array, and an optional `env` table of literal values. Verona removes recognized provider credential variables and `VERONA_LOG_PRIVATE` from the child's environment after applying the table. The server runs in its own process group, and Verona kills the group when it stops the server, so a process the server started, such as `node` under `npx`, does not outlive it. A NUL byte in the `command` or `args` of an enabled server rejects the declaration, with an error that names the server and the field and leaves out the value. A variable name in `env` must be non-empty and contain no `=` and no NUL byte, and a value must contain no NUL byte. A variable that breaks these rules rejects the declaration too. Use `url` for a Streamable HTTP endpoint. Verona allows 10 seconds to connect to a Streamable HTTP server, identifies itself with a `verona/<version>` user agent and does not follow redirects.

```toml
[mcp.servers.notes]
command = "notes-mcp"
args = ["serve"]
enabled_tools = ["search", "get"]
disabled_tools = ["get"]

[mcp.servers.docs]
url = "https://docs.example.com/mcp"
enabled = false
```

An omitted allowlist includes every local tool, an empty allowlist includes none, and the denylist takes precedence. In this example the model sees `mcp__notes__search`. The registry applies conservative permission hints to every configured server.

For a working stdio example, [try Serena on a sample C++ project](testing/serena.md). The recipe measures the added declarations and the results of three symbol queries without a live model.

When a server advertises MCP resources, the same filters govern two additional local tool names, `verona_list_resources` and `verona_read_resource`. Add both to `enabled_tools` to include them alongside an explicit selection of server tools. To block reads, disable `verona_read_resource` even if listing is disabled. A caller can supply a known URI directly.

For example, `mcp__notes__verona_list_resources` takes `{}` for the first page. If the result has a `nextCursor`, pass its exact value as `cursor` for the next page. Call `mcp__notes__verona_read_resource` with `{"uri":"notes://project/today"}` to return the server’s ordered text and base64 blob parts. Verona sends the URI to that server and never opens it locally. Each page or complete read is limited to 256 KiB of compact JSON. An oversized response fails without returning partial data. Verona reserves these two names in every MCP namespace and rejects a server tool that uses either one.

Verona records the `mimeType` of an image in a tool result as the server sent it. It compares media types without regard to case or parameters, so an image typed `image/PNG` counts as PNG, and the Anthropic adapter sends it as `image/png`. An image whose `mimeType` is not a valid media type, such as `png`, is replaced by a short text notice that names the type and omits the image data. The rest of the result is kept.

Verona sorts enabled tools by local name within each MCP server. New CLI and editor sessions declare the first 64 per server and retain the rest in the epoch’s deferred catalogue. The model can use [`tool_search`](user-guide.md#find-and-load-deferred-tools) to load a tool beyond that prefix. A Claude Code subagent that [denies `tool_search` or `call_tool`](../crates/verona-commands/README.md#claude-code-compatibility) can’t, so it starts with all of the server’s tools that it may use. Searches respect `enabled_tools` and `disabled_tools`. To grant or deny execution, write the permission rule for the qualified target name, such as `mcp__notes__archive`. Permission to search never grants permission to run the target.

Catalogue reads reuse complete lists only on the original connection, until the earliest page expires or the server reports a change. A missing `ttlMs` requires another read. A missing or mixed `cacheScope` counts as private. Private catalogues on OAuth connections require a new read because credentials can change. Resource and prompt replies are never cached.

With the Claude source enabled, Verona also reads `mcpServers` from the host's Claude state file, its entry for this canonical project, and the checkout-root `.mcp.json`, in that order. Verona's native declarations take precedence. A native entry with only filters and enablement can configure an imported server of the same name. Disable a native server with `enabled = false` or a JSON declaration with `"disabled": true`.

So you can keep a filter in your own settings for a server that a project declares:

```toml
[mcp.servers.lab]
enabled_tools = ["search"]
```

In a project without a server named `lab`, this entry starts nothing and stops no session. If the `.mcp.json` that declares `lab` awaits checkout approval, the filter applies from the approval on. The checkout's own Verona settings can then replace it, as they can any other setting of yours. Verona cannot tell whether an entry with neither `command` nor `url` is meant for another project or lacks one of the two. If no server in use has its name and none awaits approval, `verona config validate` and `verona doctor` therefore give a warning, which names the entry and its file. An invalid flag, filter or server name is still an error, and so is a transport field, such as `args` or `env`, without a `command` or `url`.

Project and checkout-local commands and the project manifest require checkout approval. Use `verona trust -C <checkout> --yes` to grant it or `--revoke` to withdraw it for future sessions. Host file declarations launch from their file's directory. Project declarations launch from the checkout root.

Run `verona config validate -C <checkout>` to check the MCP declarations that startup would use for that checkout. It applies the same trust settings, Claude source switches and native overrides. Validation runs offline without resolving credentials, launching commands or contacting servers. An invalid declaration that awaits approval does not make the validation fail. `verona doctor` warns about it. Run the validation again after changing trust to check any newly active declarations.

Verona records each server’s catalogue when opening a session and checks for change notifications before subsequent invocations. A notification that reaches Verona before a tool’s result is seen by the check that follows that result. A changed catalogue produces a new journal snapshot. The model keeps the same declarations throughout its current epoch, including after a restart. Verona refuses calls when the latest catalogue removes a tool or changes its input schema. To use newly offered tools, open a new session with a freshly started CLI or editor launcher.

### Reviewing MCP tool changes

Verona marks server descriptions and results as untrusted. A selected description counts as external evidence for `when_untrusted` rules even before the first call. Each tool description shown to the model fits within 4,096 UTF-8 bytes, including its warning and any truncation marker. A `description` string inside a schema that exceeds this limit causes the catalogue read to fail. The permission check fingerprints the complete text and both schemas, so a change beyond the displayed portion still counts.

When you remember a tool approval, Verona binds it to that qualified name and description version. A new version needs explicit approval, even if a broader rule would normally allow the call. The approval prompt shows the changed description. Deny it if you cannot verify the change. Unattended sessions refuse the call. A change during approval prevents dispatch until the catalogue can be checked again.

The saved rule records the version as `mcp_description_id`, 64 lowercase hexadecimal digits. Only an `allow` rule for one exact MCP tool name, with no `args`, can carry it. Verona refuses to load configuration whose `mcp_description_id` is not in that form, and the error names the file and the `permissions.rules` key.

Existing name-only rules remain general policies. They have no saved description to compare across sessions. Within an epoch Verona also checks for changes against the frozen declaration. A description-only update can be approved without rewriting that declaration. Open a new session to show the updated definition to the model.

### Answering an MCP form

An approved tool on a [2026-07-28 MCP server](https://modelcontextprotocol.io/specification/2026-07-28/client/elicitation) can pause for input. Connect a native client with `structured_questions`, subscribe to the session and use `session/answer_question` with the current question's operation ID. Each form has its own ID. The session must offer `ask_user` and allow the question.

Check the server and tool named above the untrusted message. The answer goes to that server. Never supply credentials, payment details or other sensitive information. You can decline, cancel, choose a displayed value or edit a response before submitting it. For one string field, enter plain text. For another single field, enter the JSON value. For multiple fields, enter a JSON object such as `{"city":"Verona","days":2}`. Verona keeps the question open if a response fails validation. URL requests and direct server callbacks cannot open a form.

Verona records the outstanding question and the command receipt. It keeps form values and server continuation state out of the conversation. As with other tools, the server's final result can include data you supplied. Headless runs and expired questions never send default answers. An interrupted call cannot resume on another connection. One call allows up to eight [continuation rounds](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr) and sixteen forms in total.

### Older MCP servers

Roots and sampling are off by default. An embedded host can opt in separately for each approved 2025-era server with `McpSource::connect_legacy` and `verona_mcp::legacy::LegacyOptions`. Project files and editor declarations cannot enable these callbacks.

Use `with_root` once per approved absolute directory to share its canonical file URI. Verona omits directories that are no longer accessible. Publishing a root grants no filesystem access.

Use `with_sampling` with a resolved [Verona role](roles.md), a nonzero token limit and a host `Sampler`. The host reviews untrusted text, records the role invocation, and decides whether to release its reply. Return `None` to decline. The server cannot select the model, add tools or request session context. Verona serializes tool calls on sampling-enabled connections and cancels a pending sample when its tool call ends. Shutdown ends both grants.

### Checkout approval

A checkout starts untrusted. Its project and checkout-local files can restrict tool calls, while grants, wider default modes, project language servers, and automatic post-edit commands require an explicit trust decision. Host credentials, provider endpoints and spending limits keep their original authority rules. Your user settings and private per-project settings apply across the same worktrees as before.

Sections marked "Host and trusted checkout" in the [section table](#built-in-sections), such as `[hooks]` and `[checks]`, need this decision. The project and checkout-local files can set them, but those values take effect only once you trust the checkout.

Run `verona trust -C <checkout>` to review the exact directory and answer the prompt. Use `--status` to inspect the decision, `--yes` to grant it explicitly, and `--revoke` to withdraw it. Interactive text runs prompt the first time a checkout requests executable settings or wider permissions. Piped input and machine-readable runs use the recorded decision without reading an answer from the prompt stream. If `verona trust` saves a decision but cannot write the result to standard output, it exits with code 1, and the error says that the decision is saved.

Verona stores trust under its host state directory. Each canonical checkout root has its own record, including linked Git worktrees. Reopening a session after a trust change re-evaluates executable settings and the configured permission mode. An active repair scope pauses its checkout-supplied check after revocation unless the host independently configures the same command. Explicit session controls remain recorded.

Embedders can call `Config::execution_settings` for the hook and server configuration authorized by the host. For credential resolution, use `Config::host_settings`.

### Lifecycle hooks

Configure an ordered array of handlers. Each name must contain at least
one non-whitespace character and be unique at its hook point. Verona
preserves the exact name, including colons and leading or trailing spaces.
Keep the same name when resuming a session so Verona can recognize a
previously completed end handler.

Higher layers replace the whole array. With `args` present, even
an empty array, Verona runs the executable directly. Without `args`, it
sends the command to the system shell. Use a positive integer timeout in
seconds. The engine's own handler deadline also applies.

```toml
[hooks]
max_continuations = 1

[[hooks.handlers]]
name = "review-input"
point = "before_tool"
type = "command"
command = "/opt/hooks/review-input"
args = []
timeout_secs = 5
failure_policy = "block"

[[hooks.handlers]]
name = "verify"
type = "verify_until_green"
command = "/opt/hooks/check"
args = ["--quick"]
timeout_secs = 10
```

The [command protocol](../crates/verona-hooks/README.md#command-hooks)
supports `session_start`, `session_end`, `user_message`, `before_tool`,
`after_tool` and `stop`. The CLI starts handlers on the first run of a new
session. Only an explicit end of the session runs `session_end` handlers,
and `verona run` and `verona serve` cannot end a session yet
([#399](https://github.com/plx/verona/issues/399)). They accept
`session_end` handlers, including imported Claude Code `SessionEnd` hooks,
but never run them. `verona config validate` and `verona doctor` name
these handlers in a warning. Closing a client or stopping a turn leaves the
session resumable.

Use `type = "verify_until_green"` without a point to check a natural turn
ending. A failed check requests another invocation with a short diagnostic.
A check that exits with 126 or 127 counts as one that could not run, as when a
shell cannot find the command. That is a [failed hook](#when-a-hook-fails) and
requests nothing.
`max_continuations` limits extra turns for the whole run. The default is one
and zero allows observation only. A final failing check at the limit stays
visible in the journal. See [bounded continuation](../crates/verona-hooks/README.md#stop-checks-and-bounded-continuation).

For a [native HTTP handler](../crates/verona-hooks/README.md#http-handlers),
set `type = "http"` and `url = "https://example.org/hook"` in place of
the command and its arguments. Verona checks `hooks.handlers.url` when
loading handlers. HTTP and HTTPS URLs may include a query but cannot
include credentials or a fragment. Use the same name, point and timeout
fields. HTTP also supports `scope_enter` and `scope_close`. The endpoint
receives the full selected event, including any message or tool arguments.
Choose a destination authorized to handle that content. For a native
`before_tool` handler, `failure_policy` defaults to `"block"`. Set
`"continue"` to keep evaluating subsequent handlers and ordinary permissions
after a recorded failure. Explicit refusals still block the tool.

User and personal hooks apply immediately. Treat them as trusted programs
that can run in **any** working directory for which they are configured.
Verona ignores hooks from `.verona/config.toml`, `.verona/config.local.toml`,
`.claude/settings.json` and `.claude/settings.local.json` until you trust
the checkout. Review the files and the programs they call before granting
trust. Restart a running host to pick up a changed decision. A fresh CLI
resume uses current settings and never replays prior hooks.
`verona doctor` and `verona config validate` check the same enabled hook
settings without launching a handler. An error in Verona's settings names the
key and where it is set. It also names the handler, if the settings read well
but the handler cannot be registered. An error in a Claude settings file names
the file, and gives the line and column of invalid JSON, or the event and the indices of the group
and the hook, counted from 0.

By default Verona also imports foreground command hooks from
[`~/.claude/settings.json` and trusted project settings](https://code.claude.com/docs/en/hooks).
An absolute `CLAUDE_CONFIG_DIR` replaces `~/.claude`. Set
`instructions.sources.claude = false` in host settings to disable the
Claude layout. The highest enabled Claude settings layer specifying
`disableAllHooks` controls the Claude import independently of Verona hooks.

Native registrations run first. Claude groups follow in user, project and
local order. When multiple groups match the same event, Verona runs each
identical command entry once at its first matching position.
Tool matchers use Verona tool names. For the supported events and limits,
see the [settings guide](../crates/verona-hooks/README.md#settings-files).

#### When a hook fails

Verona logs the warning `a hook failed`, which the default log level shows. The
`hook` field is the handler's name and `point` is where it ran. An imported
Claude hook is named after its place in the settings file: `claude`, the layer
(`user`, `project` or `local`), the event, and the indices of the group and the
hook, as in `claude.user.PreToolUse.0.0`. The `failure` field gives the reason:

| `failure` | Meaning |
| --- | --- |
| `program not found` | The program does not exist. The interpreter in a script's `#!` line or the working directory can be missing too. |
| `not allowed to run the program` | The file is not executable, or the operating system refuses it for another reason. |
| `could not start (OS error 20)`, or another number | The operating system could not start the program for another reason. |
| `timed out` | The hook's own timeout passed. |
| `stopped at the engine's time limit` | The engine's deadline for a handler came before the hook's timeout. |
| `exited with status 127`, or another number | A command left with a status other than 0 or 2. For a `verify_until_green` check, only 126 and 127 are a failed run. If a `command` hook also printed a JSON reply, the reply counts and the run has not failed, except at `before_tool` with the failure policy `"block"`. A shell uses 127 for a command that it cannot find and 126 for one that it cannot run. |
| `exited with status 2, probably because its script is missing` | A `stop` command left with status 2, printed nothing to its standard output and wrote `No such file` or `can't open` to its error output. Correct the path of the script. If the hook asks for another turn on purpose, see [how to give such a reason](../crates/verona-hooks/README.md#command-hooks). |
| `ended by a signal` | The command ended without a status. |
| `connection refused` | Nothing listens at the address of an HTTP hook. |
| `could not connect` | No connection for another reason, such as an unknown host or a certificate that is not trusted. |
| `HTTP status 403`, or another number | The endpoint answered with this status. A 3xx is a redirect, which Verona does not follow. |
| `request failed` | The request failed in another way, such as a connection that closed early. |
| `could not read the reply`, `reply too long` or `invalid reply` | The hook ran, but Verona could not use its output or its HTTP reply. |
| `reply does not apply to this event` | The reply is well formed but asks for something that this point does not allow. |

A hook from a library host can also give `handler returned an error`, `handler
panicked` or another fixed text.

`failed_runs` counts the hook's failed runs at that point since Verona opened
the session. If the hook keeps failing, the warning comes back at most once
every ten minutes, even if the reason changes. Each session, including a child
session, counts and warns on its own. Each failed run is in the journal, with a
shorter text. An interrupted hook gives no warning.

The warning leaves out the command, its arguments and environment, the URL,
and the hook's output. It does show the name, which the journal also stores
and the model can read, so keep secrets out of names.

Only a failed `before_tool` hook can stop anything: the
[failure policy](../crates/verona-hooks/README.md#settings-files) says whether
the tool call goes on. At every other point the turn goes on as if the hook had
said nothing. A script that has nothing to report must exit with 0. For
example, `grep -q` as the last command exits with 1 when it finds no match, and
that counts as a failed run.

## Editing tools by model

By default GPT, ChatGPT and numbered OpenAI reasoning models receive `apply_patch`. Claude and other model families receive `edit` and `multi_edit`. Both interfaces include `write`. `apply_patch`, `edit` and `multi_edit` all keep the encoding and byte order mark of a file they change, refuse a binary file or one they cannot decode without loss, and write inserted lines in the file's most common line ending. A file that `apply_patch` adds is UTF-8. Each invocation records the interface sent to the selected model.

```toml
[editing]
default = "exact-replace"

[editing.families]
gpt = "patch"
claude = "exact-replace"
```

A family matches the model ID on a hyphen boundary after any provider prefix, such as `openai/`, and any platform prefix, such as the `us.anthropic.` of the Bedrock inference profile `us.anthropic.claude-sonnet-4-6`, so `claude` applies to that profile too. A more specific family such as `claude-opus` overrides `claude`. The longest matching family takes precedence over `default`. A patch can add, update, move or delete multiple files. Protected paths and permission rules apply to every source and destination. Read existing files before patching them.

Some providers tie a model's reasoning to the tools it was offered. While Verona sends earlier reasoning back, it therefore keeps the edit tools that the reasoning was produced with. For example, with `claude-sonnet = "patch"`, a session that starts on a Sonnet model keeps `apply_patch` when you switch to an Opus model. The Opus model gets `edit` and `multi_edit` once none of that reasoning is left to send, for example after compaction. To use them right away, start a new session.

## Anthropic prompt cache

Set `prompt_cache.anthropic_ttl` to `"5m"` (the default) or `"1h"` for the marked prefixes in Messages requests. This includes Claude on Amazon Bedrock and Vertex AI. Vertex AI rejects the one-hour lifetime for some Claude 3 models. The longer setting changes the lifetime and the provider’s cache-write price. Each request retains the lifetime that was actually sent.

```toml
[prompt_cache]
anthropic_ttl = "1h"
```

Run `verona inspect cache` to see reported cache reads and writes in session order. Add `--session ID` to select a session or `--json` for structured output. The inspector compares the frozen wire bodies and reports a JSON pointer for the first different block. It flags repeated zero reads when a previously written prefix appears reusable. Missing counters stay unknown, and the report contains positions and counts without prompt text.

The report covers every request recorded in the Anthropic Messages format, including Claude on Amazon Bedrock and Vertex AI. Verona compares requests only when they use the same provider, model and beta flags. The summary of a fetched page and the handoff of a compaction are billed too, so the report lists them. Each is compared only with earlier requests of its own kind, never with the conversation. Sessions from before Verona recorded the format list only requests sent through the `anthropic` provider.

## Remembered approvals

An interactive approver can allow one tool call and remember the suggested rule. Session scope keeps the grant in that session's journal, including after reopening it. Project scope writes to your private project configuration shared across linked worktrees. User scope writes to your user configuration. Shared-project scope writes to the current checkout's `.verona/config.toml`. A new session still applies the normal trust policy for project-supplied rules.

New sessions in a running engine can use grants saved in user or personal settings, and shared-project grants in a trusted checkout. The engine checks that each new grant still appears in its file. When an active profile defines its own rule array, Verona writes the grant to that array. A profile that inherits the base rules continues to use the base array. Verona preserves existing TOML comments, serializes simultaneous approvals for the same file and skips duplicate rules. The operation records the user's decision before updating configuration. If the write fails, the operation records the error and the tool does not run.

A session's journal can hold a grant from a newer version of Verona. If the grant has a field that this version does not know, the field might limit it, so Verona does not apply the grant. The session still opens and keeps the grant, and a call that relied on it needs approval again.

## Approval timeout

`verona serve` and ACP editors ask a person before a call that needs approval. By default Verona waits for the answer as long as it takes. To deny the call when no one answers in time, set `approval_timeout_ms`.

```toml
[permissions]
approval_timeout_ms = 300000
```

The value is a whole number of milliseconds from 1 through 86400000, which is one day. When it passes, Verona denies the call and removes the question from the pending approvals that [protocol clients](protocol.md) see. The model learns that no one approved the call in time. An ACP editor may keep showing its dialog, but an answer after the timeout has no effect. A timeout never allows a call or remembers a rule, so project and checkout-local files can set it like any other restriction. A headless run has no one to ask, so it denies such calls at once. `verona config validate` and `verona doctor` report a value out of range.

Both `verona config validate` and `verona doctor` compile the active
permission rules and check their examples. They use the working directory
selected with `-C` and the same home directory as a session. An untrusted
checkout cannot add an allowance. For an invalid glob or a failed example,
`config validate` names the rule and where its list is set. `doctor` reports
a failed `permissions` check, which names the list and where it is set
without printing rule values, and continues its other checks. Neither command
runs the example calls.

`verona run` and `verona sessions resume` make the same check and stop with
the same error before they send a model request. `verona serve` checks the
rules when a client first opens a session. If one can't be used, the server
keeps running but refuses to start or resume a session until you correct the
rule. After a session has opened, the server keeps the rules that it loaded,
so restart it to use a changed file. A rule in your user configuration stops
the sessions of every project, and one in a checkout stops only the sessions
there.

```text
checking permissions.rules[1] from /home/me/.config/verona/config.toml:3:1 (user layer): rule 1 of the user rules has an invalid glob `{a`: error parsing glob '{a': unclosed alternate group; missing '}' (maybe escape '{' with '[{]'?)
```

The number in brackets is the entry's place in its list, counting from 0. The
line is the one where the list starts. The number after `rule` counts the
rules that Verona uses from the whole layer, so the two can differ.

A field that Verona does not know is an error anywhere in a rule, including
its argument patterns and its examples. If Verona ignored a misspelled
`args`, an allow rule would cover every call to its tools. The error names
the configuration layer, the field and the rule's place in that layer's
`permissions.rules`, counting from 0. A tool selector and each argument
pattern take exactly one key. If one has a second key, the error names
`tool` or `args` instead of that key. `verona run` stops with the same error.

```text
reading permissions.rules from /home/me/.config/verona/config.toml:1:15 (user layer): rule 1 of the user rules: unknown field `arg`, expected one of `effect`, `tool`, `when_untrusted`, `mcp_description_id`, `args`, `examples`
```

## Rules for untrusted observations

Use `when_untrusted = true` on an `ask` or `deny` rule to require extra
scrutiny when the model has seen external evidence. For example, this rule
asks before a write even in `accept-edits` mode when a result is in context.

```toml
[[permissions.rules]]
effect = "ask"
tool = { name = "write" }
when_untrusted = true
```

Verona checks the selected input to the successful model invocation. Tool
results, including web and MCP output, provider-run tool results, documents
and selected tool traces are untrusted evidence. The same condition applies
to every call proposed together. A result from one call first affects a
later request that includes it. Rewinding past the observation removes its
effect unless another observation remains.

When compaction summarizes evidence, the handoff keeps the restriction
and a notice even if the summary omits the original wording. Verona checks
the original blocks of selected excerpts, including provider-run tool
results and documents, across restarts. If an original is unavailable, the
restriction still applies. A read on a discarded branch does not affect
an unrelated request.

The rule order stays the same. An explicit denial still wins. A conditional
allowance is invalid. Without the condition the rule keeps its usual meaning.
Text in a result cannot grant permission, even when the provider carries it
in a user message.

New epochs include a notice inside each harness tool result before sending
it to the model. Verona preserves the archived receipt and any native
provider payloads. Older epochs retain their previous rendering so signed
provider content keeps its original message prefix. The permission check
uses the structured sources in both cases.

## Shell permission rules

The `shell` tool checks each literal command joined by a pipe, newline, semicolon, `&&` or `||`. A newline after the last command of a pipeline starts a new command. A newline inside a quoted argument stays in that argument. Every member needs an allowance. A deny rule on any member refuses the whole line, and an uncovered member normally requires approval. Patterns match program names and arguments after quote removal. A literal space between pattern words requires an argument boundary. A wildcard `*` can span multiple arguments.

The scheduler analyzes `bash -c`, `sh -c` and `dash -c`. Other interpreters and unsupported constructs, including substitutions and redirection to ordinary files, are opaque. Opaque calls cannot match an allow rule. Bypass mode still honors explicit deny and ask rules.

Each rule can declare sample calls in `examples.matches` and `examples.not_matches`. Supply the tool name, its arguments, and the command or path fields its registration declares. Verona checks these examples when it compiles the rules. A mismatch identifies the rule and example and prevents use of that rule set.

```toml
[[permissions.rules]]
effect = "allow"
tool = { name = "shell" }
args = [{ command = "git status" }]

[[permissions.rules.examples.matches]]
tool = "shell"
command_arg = "command"
args = { command = "git status && git status" }

[[permissions.rules.examples.not_matches]]
tool = "shell"
command_arg = "command"
args = { command = "git status && pwd" }
```

## Web fetch domains

`web_fetch` sends one HTTP or HTTPS GET request. In default mode, a request needs approval or an allow rule. In a headless session with no approver, an unmatched request is denied. The permission check runs before the request. A deny rule takes precedence even in bypass mode. Plan mode disables outbound fetches.

```toml
[[permissions.rules]]
effect = "allow"
tool = { name = "web_fetch" }
args = [{ domain = "docs.example.org" }]

[[permissions.rules]]
effect = "deny"
tool = { name = "web_fetch" }
args = [{ domain = "*.private.example.org" }]
```

A domain is an exact hostname, an IP address, or a wildcard beginning with `*.`. The wildcard requires at least one subdomain label. It excludes the parent itself. Matching uses the parsed URL host, with case and internationalized names normalized. Domain rules cover all ports and paths on that host and both HTTP and HTTPS. A remembered approval suggests just that host. Domain rules do not restrict which IP addresses DNS can return.

Verona refuses URLs with embedded credentials. Keep sensitive data out of URLs, which appear in the tool call. Redirects require a separate request and permission check. The tool accepts UTF-8 HTML, Markdown or plain text, and requests uncompressed content. The operation times out after 15 seconds. Downloads over 1 MiB are rejected. The first 64 KiB of converted text is returned at a character boundary with a truncation notice if needed.

## Web search

Search is off by default. Enable either option or both in user or personal
configuration. Project and checkout-local files cannot enable hosted search
or choose a search service, even in a trusted checkout.

```toml
[web_search]
hosted = true
searxng_url = "https://search.example.org/search"
```

`hosted = true` lets a supported provider search during inference. Searches
may incur provider charges and disclose queries to the provider and its
search service. The provider cannot pause for individual approvals. Plan
mode and any potentially applicable ask or deny rule for `web_search`
prevent hosted execution. This includes conditional rules and tool globs.
A managed allow-only policy without an unrestricted managed grant also
prevents it. The `verona` CLI has no managed settings source, so managed
rules and the managed ceiling apply only when a host that embeds Verona
sets them through `SchedulerConfig::rules`. Managed policy is tracked in
[#138](https://github.com/plx/verona/issues/138).

Verona checks the mode and the rules before every send, also before a retry.
If you enter plan mode while a request that offers hosted search still waits
for a retry, for a [rate limit](roles.md#provider-rate-limits) or for its
answer to start, Verona stops it and sends a new request without hosted
search. With a token or cost
[budget](user-guide.md#set-spending-and-time-limits), the run stops there
instead, because the usage of the stopped request is unknown. Once an answer
has started, the provider can still search until the answer ends.

Verona selects [basic Claude search](https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool)
for recognized Opus and Haiku models from 4.5 on, Sonnet models from 4.6 on,
Fable and Mythos 5 models and Mythos Preview, with up to three searches per
request. It selects [Responses web search](https://developers.openai.com/api/docs/guides/tools-web-search)
for supported GPT models, including GPT-5.4 and GPT-6.2 Astra. Native
results and citations retain their provider format when a session resumes.

A session can continue on another provider after a hosted search, for
example when Verona falls back to it. A provider with a different message
format cannot read the search. It receives the text of the answer, but not
the query, the results or the links of the citations. Those stay in the
session.

When hosted search is off or unavailable for the selected model or policy,
Verona can offer the ordinary `web_search` tool. It sends one GET request
with `q` and `format=json` to the configured [SearXNG API](https://docs.searxng.org/dev/search_api.html).
Enable JSON output on that service. Use an HTTPS endpoint without
credentials, a query or a fragment. HTTP also works on
[loopback](#provider-endpoints), including `localhost`. Verona checks
`web_search.searxng_url` when it reads the host settings and names the
key in validation errors. Redirects are refused. Queries are limited to
512 characters, downloads to 1 MiB and requests to 15 seconds. The tool
returns up to eight untrusted titles, URLs and snippets. In default mode
it requires approval or a matching allow rule. Plan mode denies the call.

An error from hosted search does not trigger a second search through the
API. Changing either setting disables search when the session resumes.
Start a new session to use the new settings.

Some providers tie a model's reasoning to the tools it was offered. While
Verona sends earlier reasoning back, it therefore keeps the search tool that
the reasoning was produced with:

- **Hosted search becomes available later:** the session does not gain it. For
  example, a session that starts in plan mode has no hosted search after you
  accept the plan, and a resumed session keeps the search tool it had. To use
  hosted search, start a new session.
- **Hosted search stops being allowed:** Verona withdraws it before the next
  request. This happens when you enter plan mode, add an ask or deny rule that
  can match `web_search`, change either setting before you resume, or switch to
  a model without it. Verona copies the conversation into a new epoch of the
  same session. The messages and tool results stay, but the earlier reasoning
  and any Responses search items are no longer sent, and the provider bills the
  whole context again. [Skill allowances](#skill-allowances) in use at that
  point end. Leaving plan mode later does not bring hosted search back.

Claude can also leave a search unfinished, when it pauses a long turn or calls
one of your tools at the same time. The next request normally finishes that
search. Verona drops the unfinished search if hosted search is no longer
allowed, or if your message or a notice from Verona comes first, because the
provider would reject the request. If hosted search went away while a turn was
paused, a notice tells the model.

If you interrupt an answer that already has a finished call to one of your
tools, the finished part of that answer stays in the conversation. This
includes the results of a finished search.

## Claude Code permission strings

Use Claude Code rule strings in the `allow`, `ask` and `deny` arrays of a Verona configuration file. You can combine them with structured `permissions.rules`. All three use the same matcher, where denying a call takes precedence over asking, and asking takes precedence over allowing. Project and checkout-local files can restrict calls. A host-controlled layer or an explicitly trusted checkout can supply an allowance.

```toml
[permissions]
allow = ["Bash(git status:*)", "Edit(./notes/**)"]
ask = ["mcp__issues__list_*"]
deny = ["Bash(git clean:*)"]
```

| Claude Code rule | Verona representation |
| --- | --- |
| `Bash` or `Bash(*)` | The `shell` tool |
| `Bash(git:*)` or `Bash(git *)` | Shell command pattern `git *`, including bare `git` |
| `Bash(printf 'two words')` | Shell command with a single argument containing a space |
| `Read` | The `read` and `view_image` tools |
| `Read(~/notes/**)` in an allow list | The `read` and `view_image` tools on the home-relative `notes` directory and its descendants |
| `Read(notes/**)` in an ask list | The `read`, `view_image`, `grep`, `glob` and `list` tools on any `notes` directory and its descendants |
| `Edit` | The `edit`, `multi_edit`, `write` and `apply_patch` tools |
| `Edit(/src/**)` in a project ask list | The `edit`, `multi_edit`, `write` and `apply_patch` tools on the workspace's `src` directory and its descendants |
| `Edit(//tmp/notes/**)` | File edits anchored at the absolute directory `/tmp/notes` |
| `mcp__issues__list_*` | Registered MCP tool names matching the `list_` prefix on the `issues` server |

A single leading slash anchors at the workspace for project rules and at `~/.claude` for user rules. Plain filenames can match at any depth. Use `./` for a workspace-relative path. Command patterns retain Verona’s shell parsing and argument boundaries.

A path rule sees through symbolic links. An `ask` or `deny` rule applies when it matches the path as written, the file it leads to, or any name the path has in between as its links are followed. An `allow` rule has to match both the path as written and the file it leads to. [Where the file tools may go](user-guide.md#where-the-file-tools-may-go)

The importer reports unsupported entries with the list name, original index and source text. One invalid entry rejects the list. Unsupported forms include negated path exceptions, scalar parameter matches, unpinned tool-name allow globs, and domain or URL rules. Path-scoped `Read` denies also require filtering search results and attachments. The importer reports this limitation. Run `verona config validate` to check a policy offline. [Claude Code permissions](https://code.claude.com/docs/en/permissions)

### Skill allowances

By default, loading a skill grants no permissions. To preapprove a specific
command while a skill is active, add a table to your user or personal project
settings. Use the absolute manifest path shown by `verona doctor --json`.
Choose a command you would allow throughout that activation.

```toml
[[permissions.skill_grants]]
manifest = "/work/site/.verona/skills/guide/SKILL.md"
allow = "Bash(printf approved)"
```

The manifest must request the same rule in its [Agent Skills
frontmatter](https://agentskills.io/specification), for example
`allowed-tools: "Bash(printf approved) Read"`. This example preapproves only
`printf approved`. The request for `Read` leaves ordinary read permissions
unchanged. Separate rules with spaces or commas outside parentheses. Rules
must match after parsing, including argument patterns. An unsupported rule
in the skill prevents the entire request from taking effect. Use
`verona config validate` to check your own tables. With an invalid table,
no session starts. The error names the file and the line where the list
starts. `verona doctor` names them in a failed `permissions.skill_grants`
check, and leaves out the values.

The table applies to the selected manifest at that path. Project and local
files cannot authorize a grant. A skill in a checkout also requires
[workspace trust](#workspace-trust). Verona checks the frozen manifest when
`load_skill` succeeds or `scope_enter` opens a scope with the `skill` option.
In the latter case, the grant belongs to the new scope.
A slash command listing a manual as a capability
grants no additional skill permissions. The allowance applies to subsequent
calls from the agent while that exact activation remains in
context. Closing its scope ends the grant. A top-level activation can last
for the session. Retrying the scope with `scope_retry` also ends it, and so do
[withdrawing hosted search](#web-search) and
[compaction](user-guide.md#continue-under-hard-context-pressure) while a scope
that opened with the skill is open. In each case the manual stays in context as
a copy, unless it is too large to show again after the compaction. While the
copy is there, loading the skill again does not renew the allowance. On resume,
removing your approval disables the allowance. Ask and deny rules, plan mode
and path protections still apply. So does managed policy when a host sets it
through `SchedulerConfig::rules`. The `verona` CLI has no managed settings source
([#138](https://github.com/plx/verona/issues/138)). As with other shell
allowances, command matching requires `bash -c`, `sh -c` or `dash -c`.

Embedders can load the same policy with
`verona_skills::grants::Policy::from_config` and install it in
`SchedulerConfig::skill_grants`. The underlying string parser is
`verona_permissions::claude::skill_allowances`.

## Checks after edits

Set a command in your user configuration, personal project configuration, environment, or CLI overrides to run it once after a batch of successful file edits. The command runs in the workspace under the session's shell permissions. Trusted checkout settings can also provide it.

```toml
[checks]
after_edit = "cargo test --quiet"
```

A nonzero exit opens a repair scope with the check output. Later edits rerun the same command. An exit code of zero closes the repair scope and leaves a one-line result in the conversation. Inspect the scope outcome to see the recorded command and result. The command setting supplies standing approval for its repair scope in manual mode. In auto lifecycle mode, the engine records a request for reviewer intervention. With no command configured, edits proceed normally.

## Login shell and toolchains

If a local shell command cannot find a tool from your terminal, you can enable login capture in your user or private project configuration on macOS and Linux. Approve the checkout with `verona trust` first. A repository setting cannot enable this feature, even in a trusted checkout.

```toml
[login_environment]
enabled = true
timeout_ms = 3000
mise = true
direnv = false
```

All three switches default to off. Enabling login capture runs your selected POSIX shell with `-lc` in the working directory at the first turn. Startup files can execute commands. Enable each manager only if it is installed and you trust its project configuration. With both enabled, Verona runs [mise exec](https://mise.jdx.dev/cli/exec.html) followed by [direnv exec](https://direnv.net/man/direnv.1.html) in the same probe. It requests offline execution with automatic mise installation disabled. It never grants manager trust. The timeout covers the whole probe and accepts 1 to 65,535 milliseconds.

Local commands inherit the captured `PATH` and toolchain paths for Rust, Go, Java, Python, Node, Ruby, SDKMAN and mise. Other exports from startup files stay out of the capture. Known provider credential variables are excluded. A command that clears its environment skips the capture, and explicit command overrides take precedence.

The session records the probe status and, on success, the variable names and a digest. The values stay in owner-only files under the project's private `login/` data directory, outside session exports. Commands can still print their own environment. If the probe fails, times out or produces more than 128 KiB of standard output, commands keep their original environment, and Verona [says why](#find-out-why-login-capture-failed). Reopening a session reuses verified paths without running startup files again. Revoking trust or disabling capture, changing checkout, or moving a session without its private data prevents reuse. Start a new session to pick up a changed profile.

The login snapshot and the private file name use the same 64 lowercase hex digits. Verona checks that format when it reads the snapshot and verifies the file contents against the session ID and working directory before reuse.

### Find out why login capture failed

`verona run` and `verona sessions resume` give the reason on standard error, once, in the turn in which Verona finds the failure. That is the first turn of the session, or a later one if the capture was interrupted or its private file cannot be used any more. For example, this is what you see if mise is on and not installed:

```text
verona run: Commands in this session do not get the toolchain paths from your login shell: the login shell exited with status 127. Start a new session to try again.
```

With `--output-format stream-json`, the text is in an event of type `notice` instead. In an [ACP editor](user-guide.md#use-verona-from-an-acp-editor), it is a message in the conversation, which is not there any more when you load the session again. The log, which also goes to standard error unless you pass `--log-file`, gets a warning with the kind of failure. That is where to look when you use `verona serve` with another client that does not show such notices.

The session records the kind of failure too, so a host that reads its journal, or [an export of it](user-guide.md#manage-and-transfer-sessions-from-rust), still has it later. It is in the snapshot of the last `snapshot.recorded` event whose source is `shell:login`. The `status` is `timed_out` if the probe took longer than `timeout_ms`. If it is `failed` or `unavailable`, the `cause` is one of these:

| `cause` | What happened |
| --- | --- |
| `not_started` | The login shell could not be started. Check that `SHELL` names a program that you can run. |
| `exit_status` | The login shell ended with a status other than zero or by a signal. A startup file can do that, and so can mise or direnv, for example if it is not installed. |
| `output_too_large` | The login shell printed more than 128 KiB. |
| `invalid_output` | The login shell ended normally, but without printing its paths. A startup file that calls `exit` does that. So does one that leaves `PATH` empty. |
| `interrupted` | You interrupted Verona while the login shell ran, or Verona stopped. |
| `missing_file` | The private file with the captured paths is gone, for example because you moved the session to another computer. |
| `unsafe_file` | The private file or its directory is a link, has the wrong type, or is open to other accounts. |
| `digest_mismatch` | The private file has changed since Verona wrote it, or you resumed the session in another working directory. A capture counts only for the directory in which the shell ran. |
| `other_variables` | The capture holds other variables than Verona captures now. This happens after you name one of them in `credentials.<provider>.env`, or after an update of Verona. |
| `io` | The system refused to create, read or write the private file, or to wait for the login shell. The message on standard error has the system's reason. |
| Any other name | A newer version of Verona recorded it. Rust code that reads the snapshot with this version gets `LoginCause::Unknown`. |

A session that an older version recorded has no `cause`. The message, the log and the session leave out paths, the values of variables and what your shell printed. To see what your startup files print and how they end, run your shell with `-lc true` yourself.

Verona does not run the login shell again for the same session, so fix the problem and start a new one. `verona config validate` checks the settings. Neither that command nor `verona doctor` can tell whether the capture works, because they would have to run your startup files.

## Your changes to the model catalog

Verona takes each model's limits and prices from a [model catalog](roles.md#which-catalog-is-in-use). To correct a value, give a model another name, or add or remove a model, write a file named `models.json` in your configuration directory, beside your `config.toml`. `verona doctor` prints that directory in its `storage.config` check. With `VERONA_HOME`, the file is `$VERONA_HOME/config/models.json`. You need no file if the catalog is right.

```json
{
  "anthropic": {
    "models": {
      "claude-opus-5-5": {
        "aliases": ["big"],
        "limit": { "output": 64000 },
        "cost": { "input": 3.5 }
      },
      "claude-opus-4-5": null
    }
  },
  "lab": {
    "models": {
      "demo": {
        "limit": { "context": 32768, "output": 4096 },
        "tool_call": true
      }
    }
  }
}
```

The file has the format of [models.dev](https://models.dev/api.json). It has an object for each provider, and in its `models` an entry for each model, by the ID that `verona models list` prints after the `/`. Write each provider and each model once, because JSON keeps only the last of two equal names.

- An entry for a model in the catalog names only what it changes. An object, such as `limit`, changes the fields that it names. Any other value, such as a list, replaces the one in the catalog.
- An entry for a model that the catalog lacks adds it if it gives both `limit.context` and `limit.output`. Without them the entry has no effect until a refresh or an upgrade brings the model. Verona also needs a transport for the provider, such as a [`chat_completions` deployment](roles.md#chat-completions-providers).
- `null` removes a value or a model. A removed model is like any other that the catalog lacks: a role with requirements, such as `main`, uses the next provider that can serve it, and a role without requirements still uses the model. To keep a role off a model, [change the role](roles.md#overriding-the-defaults) instead.

| Field | What it sets |
| --- | --- |
| `aliases` | Other names for the model, in a list. Use them with `--model`, as the `model` of a role, in a client's [`model_override`](protocol.md), and for an Anthropic model in a [Claude Code agent file](user-guide.md#the-model-of-a-claude-code-agent). The provider gets the model's ID. |
| `limit.context`, `limit.input`, `limit.output` | Token limits: the context window, the input if the provider limits it further, and one response. |
| `cost.input`, `cost.output`, `cost.cache_read`, `cost.cache_write` | US dollars per million tokens. |
| `tool_call`, `reasoning`, `structured_output`, `caching` | What the model supports, `true` or `false`. |
| `modalities.input`, `modalities.output` | Lists of `text`, `image`, `pdf`, `audio` and `video`. |
| `name`, `kind`, `knowledge`, `release_date`, `deprecation_date`, `status` | The display name, `llm` or `decision`, the dates and the release status. |

**What sees the changes.** Verona applies the file to the catalog that it would use without it: the bundled or the saved one, with the models of your `chat_completions` deployments. Every new session, `verona models`, `verona doctor` and `verona config validate` use the result. `verona usage` uses it for a session that recorded no catalog. `verona models refresh` replaces only the saved catalog, so your changes stay. A resumed session keeps the catalog that it recorded, and its new child sessions use the current one. `verona serve` reads the file when it loads the other settings, so restart it after a change.

**See what comes from your file.** `verona doctor` lists each changed model with the fields that differ, and warns about entries without effect, such as a misspelled field. `verona config validate` gives the same warning. With `--json`, `verona models list`, `roles` and `resolve` have the file, its `changes` and its `unused` entries in `catalog.overrides`, which is `null` without a file.

**A mistake stops the session.** If Verona cannot read the file, or if it gives a wrong type, a negative price, limits that no session can use or a name that another model has, every command that needs the catalog fails and names the file:

```text
verona run: reading /home/me/.config/verona/models.json: cannot use the model catalog overrides in the user's models.json: alias big of anthropic/claude-opus-5-5 is already taken
```

A client of `verona serve` gets the same reason without the path. `verona models refresh` works without a valid file. The file can be a link, as `config.toml` can, but a link that leads nowhere is an error.

**What the file cannot do.** No setting names the file, and Verona looks for it nowhere else, so a checkout cannot change the catalog. The file cannot change how long a provider keeps your data. Verona's own [records](roles.md#data-retention) say that for each model ID, whatever name you use for the model, and an entry cannot change an ID. A [budget](user-guide.md#set-spending-and-time-limits) for cost does use your prices.

## Environment and storage

A double underscore separates nested configuration keys. For example, `VERONA_PROVIDERS__ANTHROPIC__ROLES__MAIN__EFFORT=high` sets `providers.anthropic.roles.main.effort`.

`VERONA_HOME` relocates the configuration, data, state, cache and log roots together. `VERONA_LOG` controls logging, and `RUST_LOG` applies when it is unset. The `--log-level`, `-v` and `-q` flags take precedence over both, and an empty value counts as unset. The loader reserves `VERONA_HOME` and `VERONA_LOG` and uses `VERONA_PROFILE` to select a named profile. It also reserves `VERONA_PROXY`, which Verona sets for a [sandboxed command with network access](user-guide.md#allow-a-domain-for-one-shell-command), so a `verona` that such a command starts does not take it for a setting. The platform table in the storage module gives the default paths for each root. [Storage layout](../crates/verona-config/src/paths.rs)

A variable that a provider's `credentials.<provider>.env` list names holds a key, so it never becomes a setting, even if its name starts with `VERONA_`. Its value stays out of `verona config show` and `verona config explain`, and Verona does not report the name as an unknown key. The list counts in any [host setting](#host-only-sections), including a profile that is not selected. It has no effect in the tracked project file or the checkout-local file.

`VERONA_LOG_PRIVATE` is reserved for [development disclosure at startup](user-guide.md#private-values-in-development). You cannot enable it through configuration or use it as a provider credential alias. Verona removes it from child environments after applying overrides, including for mounted guests.
Log levels cannot change a value's privacy or enable raw content logging.
See [Add a diagnostic](logging.md) for the field policy and checks.

Verona finds your home directory one way for the default storage roots, `~` in permission rules, key file paths and `instructions.external_imports`, `@~/` instruction imports, and the personal Claude and Codex directories. On macOS and Linux it uses `HOME` when that is set and not empty, and otherwise your account's home directory. A relative `HOME` is ignored, and Verona then has no home directory: set `VERONA_HOME` to choose where it keeps its files. Permission rules anchored at `~` are then rejected, `~` in key file paths is not expanded, and `@~/` instruction imports and `~/` entries of `instructions.external_imports` are skipped. `verona doctor` reports the home directory it found.

Verona reads a few other variables once, when it starts: `CLAUDE_CONFIG_DIR` and `CODEX_HOME` for the other harnesses' directories, `SHELL` for the shell that runs commands, `PATH` to find language servers, and `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL` and `GEMINI_BASE_URL` for provider endpoints. An empty value counts as unset, so an empty base-URL variable selects the provider's default endpoint. A relative `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `SHELL` is ignored, as a relative `HOME` is, and so is each relative entry in `PATH`. These rules decide only how Verona uses the values. They do not change the environment that commands inherit. [Environment snapshot](../crates/verona-config/src/env_snapshot.rs)

## Anthropic reasoning controls

A role’s `effort` setting is checked against the selected Messages model before Verona sends the request. For example, `high` works on Opus 4.5, but that model rejects `max` and `xhigh`. Sonnet 4.6 and Opus 4.6 accept `max` and reject `xhigh`. On a deployment that Verona does not recognize, omit explicit reasoning settings to use the provider defaults.

| Model | Thinking configuration |
| --- | --- |
| Opus 5.6, Sonnet 5.6, Opus 5.5, Fable 5.x and Mythos 5.x | Adaptive thinking is always active. Use omitted display to hide the summary. |
| Sonnet 5.5 | Adaptive thinking, with the provider-specific `between_tools` alternative at low, medium or high effort. |
| Opus 5, Haiku 5.5, Sonnet 5, Opus 4.7 and 4.8 | Adaptive thinking. Opus 5 and Haiku 5.5 allow disabled thinking at high effort or below. |
| Sonnet 4.6 and Opus 4.6 | Adaptive or manual thinking. Both support summarized and omitted display. |
| Opus 4.5 and Haiku 4.5 | Supply a manual token budget to enable thinking. Opus 4.5 also accepts low, medium or high effort independently. |

The models in the last row are the only ones that accept a conversation ending with an assistant turn (prefill), and they accept a forced tool choice, which Opus 5.6, Sonnet 5.6, Opus 5.5, Sonnet 5.5, Fable 5.1 and 5.2 and Mythos 5.1 and 5.2 reject. [Prefill](https://platform.claude.com/docs/en/build-with-claude/working-with-messages#putting-words-in-claudes-mouth) · [Forced tool use](https://platform.claude.com/docs/en/agents-and-tools/tool-use/define-tools#forcing-tool-use)

Manual budgets start at 1,024 tokens and normally must leave room within `max_tokens`. With tools and the interleaved-thinking beta, a supported manual model such as Sonnet 4.6 can use a larger budget across tool calls. Opus 4.6 only interleaves in adaptive mode. The same checks apply to provider-specific extras. [Thinking configurations](https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting) · [Manual budget rules](https://platform.claude.com/docs/en/build-with-claude/extended-thinking) · [Effort levels](https://platform.claude.com/docs/en/build-with-claude/effort)

## Engine decision points

Library hosts can load `verona_core::decisions::Registry::from_config`
with an explicit list of constructed backends. No point is active by
default. The registry reads host settings and excludes project and checkout
files. A model name in configuration never constructs a network client.
Choose either a direct `backend` or a [decision role](roles.md#decision-roles).

```toml
[decision.points.route]
policy_id = "pol_route.suggest@2"
policy = { mode = "cascade", threshold = 0.8 }
backend = "rules"
prompt_version = "compare-v1"
max_chars = 12000
timeout_ms = 4000
shadow = true
```

Use the exact backend name, a versioned policy ID and a version for the
question text and answer options. For local rules, build `RulesBackend`
from the same host settings. Wrap it in `Backend::Portable`. For pinned
Snap use `Backend::Snap` to keep sanitized wire evidence in addition to
the normalized answers. A remote backend receives the retained state and
question, so only enable one for data the provider may process.

Call `Registry::consult` with a session, a `DecisionPointKey`, subject, typed
question and cancellation token. Build the key from the point's name with
`DecisionPointKey::new`, or with `DecisionPointKey::from_static` for a name
fixed in code, such as the reserved `APPROVAL_ASSESSMENT`. The engine snapshots the proposed action, selected
context, policy and control identities before querying. The cap counts
section body characters. The default is 12,000. The deadline covers queue
and service time. For background work, prepare with the session writer,
run the returned work independently, then commit against the current
subject. A changed action, control, grant, message or selected revision
invalidates pending advice. An unrelated journal entry does not.

For an invocation question, the first section identifies the selected
assistant output by invocation and entry. The engine verifies its contents
against the recorded response. If the target has left the selected context,
has no visible output, includes omitted blocks or exceeds the cap, the
engine records an incomplete consultation and skips the backend call.

Only `ResultRecord::answer()` returns admitted advice. The example keeps
answers observational. Tool proposals always remain observational, even if
the point omits `shadow`. Ordinary points apply their configured mode to a
complete, on-time answer. All modes except `replace` require confidence at
or above the threshold. Truncation, unavailable evidence, failure or
cancellation leaves the caller with no answer. This interface never grants
permission, chooses an approver or executes a proposal.

The engine checks the selected content and its recorded sources before
rendering. When the context includes untrusted evidence, such as a tool
result or a summary derived from one, the dataset records
`context.untrusted = true`. Even a confident, complete ordinary answer is
withheld (`untrusted`), including in `replace` mode. A shadow observation
remains `shadow`. Quoting tool output labels in plain text has no effect.

Inspect `verona_core::decisions::records` for preparations and their linked
completions. A preparation without a completion remains incomplete on
restart. Replay makes no provider calls. The session stores these private
datasets as harness-authored `verona.decision.v1` exports. They stay outside
attempt outcomes and archive search, but full session bundles contain
their input and output. Keep those bundles private.

### Approval assessments

Use an assessment to measure what a model would suggest while the existing
permission rules and human approval process continue to decide each call.
The library reserves the key `approval_assessment`. Set
`purpose = "approval_assessment"` on a custom point to apply the same
restrictions. This example defines a point for an explicit host consultation.

```toml
[decision.points.drawing]
purpose = "approval_assessment"
policy_id = "pol_drawing.assessment@1"
policy = { mode = "assist", threshold = 0.95 }
backend = "rules"
prompt_version = "review-v1"
timeout_ms = 500
shadow = true
```

`verona config validate` and registry loading require `shadow = true` and
`policy.mode = "assist"` for these points. A role must keep its entire
fallback chain within decision roles. The generic `guard` mode lets a
proposer decide when a prediction is uncertain, so it cannot perform an
assessment. An unavailable backend, disagreement, missing evidence, a
changed proposal or changed controls never give the proposer permission.
No result alters prompts, creates a remembered grant or overrides a deny.

There is no model-based admission mode. A future policy would first need
to specify independently which actions qualify, how to enforce those limits
at dispatch and who decides when the evidence is incomplete or uncertain.

## Offline decision rules

To measure proposed tool actions without affecting permissions, see
[private approval observation](testing/decision-evaluation.md#observe-a-session).
Only host settings can enable `[decision.shadow]`. The CLI uses local rules.

The `verona-decision` rules backend answers typed questions from the retained state of a decision point. Configure the rules in priority order. The first rule whose regular expressions match the question instructions and a state section, and whose option is among the question's labels, selects that option. An optional `section` restricts the state match to an exact section title. Matches stay within one section. Regular expressions search for substrings by default. Use `^` and `$` to match the entire input.

```toml
[[decision.rules]]
question = '^Which activity comes next\?$'
section = 'Build result'
state = '^tests passed$'
option = 'review'
confidence = 0.9
```

The configured confidence is between zero and one and is evaluated by the decision point's existing threshold policy. If no rule applies, the consultation escalates. A higher configuration layer can replace the rules array. This backend is available to consumers of the decision API.

## Observe routing and completion

Library hosts can measure two steps in `AgentLoop`. Both are off by
default. The CLI does not install either observer. Configure either point
or both in a host file.

```toml
[roles.lite]
kind = "llm"

[roles.expert]
kind = "llm"

[decision.points.routing]
policy_id = "pol_route.next@1"
policy = { mode = "cascade", threshold = 0.9 }
backend = "rules"
prompt_version = "route-v1"
timeout_ms = 5000
shadow = true

[decision.points.stop_check]
policy_id = "pol_stop.check@1"
policy = { mode = "guard", threshold = 0.9 }
backend = "rules"
prompt_version = "stop-v1"
timeout_ms = 5000
shadow = true
```

Build the [local rules](#offline-decision-rules) backend from host
settings and pass it to `verona_core::decisions::turn::Config::from_config`.
For routing, supply `Some(Routes { routine: "lite".into(), hard: "expert".into() })`.
These must be distinct host language roles. For a stop check alone, pass
`None`. Both points require `shadow = true`. A decision role can replace
the direct backend only if its entire fallback chain uses decision roles.
Only provide backends allowed to receive the private selected transcript.

Pass explicit per-point limits, for example `Limits { concurrency: 1,
max_requests: 20 }`. Install a returned configuration with
`agent.with_turn_shadow(config)`. Before sending a normal model request,
the routing question offers `routine` and `hard` with the candidate roles
in the option descriptions. It observes the selected path after any
compaction. A fallback gets a new observation with newly included messages.
Retries of identical request bytes share the original observation.
Only an accepted final end-turn response triggers
the yes/no completion check. A pause, queued continuation or output
correction does not count as completion.

The loop keeps its model and stopping behavior regardless of the answers.
After execution, `agent.finish_turn_shadow().await` drains pending work
and reports recording failures separately. Read each linked
`observation.response` from `decisions::records` for offline comparison.
Results may already be stale as the loop advances. Count skips, timeouts
and incomplete evidence separately from answers. Neither point contributes
to the approval dataset or returns actionable advice.

## Instruction files and imports

Verona reads user instructions first, then project instructions from the repository root to the working directory. In a directory containing both files, `AGENTS.md` precedes `CLAUDE.md` by default. Set `precedence = "agents_last"` to place `AGENTS.md` last. Verona loads these files when a session starts. It loads more of them when the agent [reaches another directory](#instruction-files-in-other-directories).

```toml
[instructions]
precedence = "agents_last"
nested = true
external_imports = ["~/notes/personal-instructions.md"]
```

In `CLAUDE.md`, use `@docs/conventions.md` to include another file. Relative imports start beside the file containing the reference. A backslash escapes a space in a filename. References inside Markdown code and quoted paths are literal. So is an `@` directly after an HTML tag, as in `<b>@docs/conventions.md</b>`, whether or not it is in a block quote. Nothing inside an HTML comment is imported. An import at the start of the line after a comment or indented code works as on any other line. A block that starts with a tag such as `<div>` or `</details>` goes on to the next blank line, so leave one before an import. Nested imports are limited to four hops. Snapshots record each loaded file once, and report cycles, unreadable paths, and omitted imports. Imported files share an additional read budget equal to the instruction content cap, 32 KiB. Configuration cannot change the cap, but a host that embeds the loader can, with `InstructionLoader::with_cap_bytes`. Oversized imports are recorded as skipped, and so are `@~/` imports when Verona has no [home directory](#environment-and-storage), and the entries of `external_imports` that [allow nothing](#which-instruction-files-a-session-may-load). `verona run` and `verona serve` [log a warning](user-guide.md#understand-startup-warnings) for each skipped or cut file, and `verona doctor` names it.

Project imports can read files in the repository. User-level imports can read files in their instruction directory. List individual external files in the host configuration to allow other paths, including home-directory paths referenced from project instructions. The loader resolves symlinks before checking that boundary. [Claude Code import syntax](https://code.claude.com/docs/en/memory#import-additional-files)

### Which instruction files a session may load

The text of an instruction file goes to the model's provider and into the session's history, and nobody is asked first. The files of a project come from its checkout, which can hold a link to any file on your disk. So Verona checks each file before it opens it.

**Files of the project.** A file, and each file that it imports, loads only if the `read` tool could read it without asking you. Verona leaves out:

- a file outside the project, such as the target of an `AGENTS.md` that is a symbolic link, unless `external_imports` lists it
- a file that matches a protected path, such as `.env`
- a file that a [`.veronaignore`](#ignore-files) file hides, or may hide because Verona cannot read that ignore file
- a file that a permission rule for `read` denies or asks about

This counts at every step of a symbolic link, not only for the file at its end. A link to another file of the project still loads, such as an `AGENTS.md` that links to `CLAUDE.md`. [Trust](#workspace-trust) in the checkout makes no difference.

When a session starts below the project root, the whole project counts as readable for the files that it starts with. The ignore files and the rules of the project hold there too, as they do for a session that starts at the root. A file that loads [later](#instruction-files-in-other-directories) must be in the working directory.

**Your own files.** The files in your Verona, Claude and Codex directories load without this check, with their imports, and you can keep them as symbolic links. Verona makes one exception. If a file of yours is in the project, or a link to it leads through the project, the checkout can change it, so it counts as a file of the project. That is so when your home directory is itself the project, or when your files are links into the repository of dotfiles that you work in.

**Files that you list.** `external_imports` allows single files outside the project, for imports and for links. Only [host settings](#host-only-sections) count. A listed file loads whatever the `read` tool may do, as your own files do.

An entry is an absolute path, or `~/` followed by a path from your home directory. `~` means the same [home directory](#environment-and-storage) as in an `@~/` import, so `~/notes/rules.md` allows the file that `@~/notes/rules.md` names. Any other entry, such as a relative path, is a configuration error. No session starts until you correct it, even if it is in a project file, whose entries allow nothing. The error names the file and the entry:

```text
verona run: /home/me/.config/verona/config.toml:2:1 (user layer): key `instructions.external_imports`: "notes/rules.md" is neither an absolute path nor `~/` followed by a path
```

An entry allows nothing in these cases:

- it cannot be resolved, for example because the file does not exist or the entry has a typing mistake
- it leads to a directory, because an entry allows one file and not the files in a directory
- it leads through a symbolic link in the project, because the checkout could point the link at another file
- it starts with `~/` and Verona has no [home directory](#environment-and-storage)

This is not an error, because a file can be missing on only one of your machines. The session starts without the file. Verona [logs a warning](user-guide.md#understand-startup-warnings), and `verona doctor` names the entry and says why.

If the `AGENTS.md` of a project links to a file outside it, sessions start without that file until you list the target:

```toml
[instructions]
external_imports = ["~/shared/AGENTS.md"]
```

Verona replaces the credentials that it knows in the text, as it does in the result of a tool. It [logs a warning](user-guide.md#understand-startup-warnings) for each file that it leaves out. `verona doctor` names the file and says why. A session that has recorded its prompt keeps it when you resume it.

### Instruction files in other directories

A repository can keep instructions beside the code that they are about, such as a `crates/parser/AGENTS.md`. When the agent works there, Verona adds them to the conversation, once.

**When.** After a successful call of `read`, `view_image`, `write`, `edit`, `multi_edit`, `apply_patch`, `list`, `glob` or `grep`, and before the next request to the model. What counts is the path in the call, after symbolic links are resolved. A shell command does not count, and neither do the files that a search finds.

**Which files.** Every instruction file from the project root down to that directory that the session does not have yet, the outermost first, with its imports. The order within a directory, the sources and the 32 KiB cap work as they do at the start. The cap applies to each load on its own. A call on a path outside the project root loads nothing.

**What is left out.** The [rule for the files of the project](#which-instruction-files-a-session-may-load) decides, as it does at the start, but only the working directory counts as readable and not the rest of the project. Otherwise the model could write a file that imports what `read` may not show it. A `before_tool` [hook](#lifecycle-hooks) does not see these loads, so it cannot stop one. Verona [logs a warning](user-guide.md#understand-startup-warnings) for a load that skips or cuts a file. It tries a skipped instruction file again when a call next reaches its directory, but not a skipped import.

**What the session records.** Each load is a `snapshot.recorded` event with the source `instructions:` and the directory. It lists every file with its digest and size, whether the cap cut it, and what was skipped and why. A load that finds the same as the last one for that directory adds no second event. The files from the start are recorded under `instructions`. A resumed session goes by these records and loads nothing twice. A session from a version without them loads no more files.

**How long it lasts.** The text counts toward the context like any other content. It leaves with the [scope](user-guide.md#work-inside-a-scope) that it was loaded in, with a rewind and with a compaction. The next call that reaches the directory loads the files again, as they are by then. Until then, the model works without them. While the text is in the context, Verona does not load a file again when it changes.

A child session starts with the files that a new session starts with, and not with those that its parent reached. It loads more in the same way.

Every directory below the project root counts, also one with code that is not yours, such as an installed dependency. To keep the instructions there away from the model, hide them with `.veronaignore`. To load no files after the start, set `nested = false`. Like `precedence`, this follows the usual [order of layers](#configuration-reference), so a project file can turn it on again over your user file. `-c instructions.nested=false` wins over every file.

## Local decision models

Verona checks `decision.local.endpoint` when it reads the host settings.
Supply the full HTTP or HTTPS request URL, including its path. Omit
credentials, queries and fragments.

A host can score typed questions with a model served by vLLM or llama.cpp's OpenAI-compatible chat endpoint. Each option is assigned a single letter in the prompt. The backend requests the first position's token log probabilities and normalizes the available scores over the offered options. If any option is missing or the question exceeds the endpoint's 20-alternative limit, the decision escalates. This path uses no provider key or bundled model weights.

```toml
[decision.local]
endpoint = "http://127.0.0.1:8000/v1/chat/completions"
model = "my-local-classifier"
calibration_temperature = 1.0
chat_template_kwargs = { enable_thinking = false }
```

Set `system_prompt` and `user_template` to the format used to train the served model. The user template receives `state`, `question` and the lettered `options`. If the template does not parse, or uses any other name, the error gives the kind of fault and the line. Set the calibration temperature from the model's own calibration data when available. Endpoint and template selection use host configuration. The `LocalBackend` implementation is available to decision-backend callers. [vLLM serving](https://docs.vllm.ai/en/latest/serving/online_serving/) · [llama.cpp server](https://github.com/ggml-org/llama.cpp/tree/master/tools/server) · [AgentDecision model card](https://huggingface.co/JevAgentHarness/AgentDecision-4B)

## Jev decisions through OpenRouter

A host using the decision library can enable [Jev](https://openrouter.ai/docs/guides/community/jev)
with the following host setting. Supply `OPENROUTER_API_KEY` through the host
environment or configure a credential source for `openrouter`.

```toml
[decision.jev]
timeout_ms = 15000
```

Call `JevBackend::from_config(&config, &resolver)` to construct the client.
Project and checkout settings cannot enable it or change its destination.
Only `DecisionBackend::answer` sends the rendered state and questions.
The host remains responsible for selecting a decision point and its policy.

Verona sends one batch to [OpenRouter's Decisions API](https://openrouter.ai/docs/guides/features/decisions)
at `https://openrouter.ai/api/alpha/decisions` with model `typesafe/jev-1.14`.
It sends each batch at most once. The timeout of 1–60,000 ms covers the whole
call. Requests are limited to 32 MiB and responses to 4 MiB.

A [choice](https://docs.typesafe.ai/primitives/choice) accepts up to 255
options. For a [yes/no question](https://docs.typesafe.ai/primitives/noul),
`noul` is the probability of yes. Each answer preserves the original option
order. Verona keeps provider confidence when present and uses the top
probability when the service omits confidence. The batch reports elapsed
time and the [USD charge](https://openrouter.ai/support/) from `usage.cost`
once for all questions.

The [response schema](https://openrouter.ai/docs/guides/features/decisions-schema)
allows providers to omit cost and choice probabilities. Verona requires
both for a metered choice response. Missing cost, incomplete distributions,
refusals, timeouts and malformed answers escalate the batch. No live calls
are needed to test this backend.

```sh
bazel test //crates/verona-decision:unit_tests --test_arg=jev::
```

## SubQ Snap decisions

A host using the decision library can send a batch of typed questions about
one state to [SubQ's Decisions API](https://docs.subq.ai/endpoints/decisions-api/).
Set `SUBQUADRATIC_API_TOKEN` or `SUBQ_API_KEY` in the host environment, or
use a credential source for `subq`. Verona checks those names in that order
and removes both from child processes. Keep keys out of configuration files.

```toml
[decision.subq]
timeout_ms = 15000
max_attempts = 1
```

Call `SubqBackend::from_config(&config, &resolver)` with a host credential
resolver. Project and checkout-local configuration cannot enable this backend.
Only a call to `answer` or `evaluate` sends state. Adding the section does
not select a session role or enable automatic approval.

Verona pins `subq-snap-1.3` at `https://api.subq.ai/v1/systemone`. The
deadline (1–60,000 ms) covers all attempts (1–3) and backoff. The defaults
above send at most once. Each retry can consume quota. The client honors
retry delays that fit the budget and backs off when no delay is supplied.
An invalid or incomplete batch yields no decision. A response over 4 MiB
is rejected. For a yes/no question, `noul` is the probability of yes. For a
choice, the selected option's probability and the provider's confidence
are separate fields. Neither establishes an application threshold.

`SubqBackend::request_body` returns the exact JSON including retained state.
Keep it private along with the original `DecisionState` and truncation records.
`evaluate` accepts a cancellation token and returns attempt status, request
IDs, elapsed time, model identity, token counts, validated wire scores and
normalized answers. Snap reports no invoice amount, so `cost_usd` stays
unknown. `SubqUsage::estimated_normal_usd` estimates text cost at
`SubqUsage::REFERENCE_RATE`, the
[December 2026 reference price](https://subq.ai/snap) of $0.04 per million
input tokens. Check [current pricing](https://docs.subq.ai/using-the-api/models/)
and [rate limits](https://docs.subq.ai/using-the-api/rate-limits/) before sending data.

### Replay or capture the synthetic contract

The [reviewed cassette](../crates/verona-decision/tests/cassettes/subq/snap.json)
was captured on 2026-12-12 UTC. All ten requests returned `subq-snap-1.3`
with 18 answers, 1,275 input tokens and no output tokens. The published
promotion implied $0 for that run, compared with $0.000051 at the reference
price. The fixture preserves synthetic build logs and response bodies,
omits credentials and replaces request IDs with local identifiers.
Replay uses only loopback, even when `VERONA_RECORD` is set.

```sh
bazel test //crates/verona-decision:unit_tests --test_arg=subq::tests::replay_snap_contract
```

For a **live** check, first confirm the account terms, available quota and
billing window. This command requires an environment key and a new directory.
It sends at most ten synthetic requests sequentially, with a 16,384-token
reservation budget based on request bytes plus framing. It stops on error
and checks observed counts after each call. Set the UTC stop time to an
authorized Unix timestamp. The example allows at most five minutes.

```sh
VERONA_RECORD=1 VERONA_SUBQ_CAPTURE="$PWD/target/snap-capture" \
  VERONA_SUBQ_STOP_UNIX="$(( $(date +%s) + 300 ))" \
  cargo test --locked -p verona-decision --lib subq::tests::capture_snap_contract -- --ignored --exact --nocapture
```

Captures are refused in CI. The recorder checks for echoed credentials
across response chunks. An interrupted capture can omit the last unchecked
chunks. Review the scratch output before sharing any part of it.
Keep provider observations separate from independent labels and
follow [SubQ's terms](https://subq.ai/terms) on model development.

## Native package discovery

An embedding host can opt into static packages with
[`PackagePlan`](../crates/verona-core/src/prepare/packages.rs). The default
plan is empty. There is no automatic search of the working directory.
The host names approved installation and user directories. Only the host
can enable `workspace`, relative to the project's config root. Project
definitions and supporting files have to pass the same [read checks as
startup instructions](#which-instruction-files-a-session-may-load).

Select packages by logical path, or inspect immediate non-hidden
subdirectories. A directory called `read` under `builtin` can export
`@builtin//read:tool`. In the absence of `package.yaml`, Verona recognizes
`MANUAL.md`, `COMMAND.md` and `tool.yaml` as public `:manual`, `:command`
and `:tool`. A manifest replaces this list completely. A nested package
needs its own manifest and explicit selection. Discovery never searches
examples or fixtures recursively.

```yaml
version: 1
resources:
  tool:
    kind: tool
    source: tool.yaml
    public: true
    dependencies: [{kind: schema, label: ":input"}]
  input: {kind: schema, source: schemas/input.json}
  guide: {kind: manual, source: MANUAL.md, public: true}
assets: [sections/windows.md]
```

A resource has a kind (`tool`, `manual`, `command`, `schema` or `view`) and a
package-relative source. Names are private unless explicitly public. In
this example only the package can refer to `:input`. An asset is a private
supporting file. For instance, a [static manual](../crates/verona-skills/README.md#literal-manuals)
can use `sections/windows.md` as one section. A host alias selects a public resource of the requested
kind. Discovery runs no code and grants no permission.

A scan accepts up to 256 directory entries or selected names, 512 files
and 32 MiB in all. A manifest can use 64 KiB and any one other file 8 MiB.
Use at most 16 components per relative path and 1024 bytes per filename
including directories. Package directories must be real directories.
A source link must stay inside the package at every hop. A parent cannot
name a file inside another package. Native capture currently requires Unix
and regular files with a single hard link. A failed scan or invalid alias
leaves the previous registration intact.

### Pin packages for an epoch

Registration resolves dependencies before publishing a change. The graph
accepts up to 4096 declarations and references combined, with at most 32
levels. A missing target, a wrong kind, a private target outside its package
or a cycle leaves the previous registration available.

An embedding host calls `PreparedPackages::freeze` with the selected
implementations, then `RequestPreamble::pin_packages` before opening the
epoch. A tool with no implementation can be inspected. An executable must
be a declared private asset. Its fixed arguments are public package data,
limited to 64 arguments of at most 4096 bytes each. Keep credentials out
of the package.

The object store keeps each input and the host's decisions. The package
revision covers its files, selected implementation, platform, runtime and
dependency revisions. Moving the installation preserves that revision.
Use `FrozenPackages::for_invocation` for a response to an earlier request.
A missing object causes an error even if a newer package is available.
The stored registration grants no authority to run it.

### Run one captured helper

An embedding host can bind a [`PackagedTool`](../crates/verona-core/src/scheduler/packaged.rs)
for one frozen executable on macOS or Linux. Supply the identity of the
available runtime, an enabled [sandbox](user-guide.md#confine-the-local-shell)
and a deadline. The host checks the operating system, architecture and
runtime identity and probes worker protocol v3 before registration.
Install the matching worker outside the checkout.

The scheduler checks the final arguments and authorizes the call before
the helper can run. Each call stages the captured bytes outside the workspace
and starts a process with a fresh empty working directory. The worker
grants read access to the executable, that directory and the system
runtime. It grants no workspace, network, credential or write access.
The worker discards inherited file descriptors beyond stdin, stdout and
stderr. It executes the program directly with its fixed argument vector
and clears the environment. Only stdin carries the model's arguments.

Each process handles one [JSON exchange](../crates/verona-tools/README.md#one-call-to-a-packaged-helper).
Up to four helpers of at most 8 MiB each can run at once per host process.
A full host refuses another launch. The supervisor limits stdout to 1 MiB
and stderr to 64 KiB. Exceeding either limit, cancellation or timeout
stops the process tree. A helper may have acted before an interruption or
invalid response.
Verona records that uncertainty and never retries automatically. The
[process tree limits](../crates/verona-process/src/lib.rs) apply, including
the macOS cleanup caveat tracked by [#1446](https://github.com/plx/verona/issues/1446).

### Native schema registration

An embedding host can [bind a schema](../crates/verona-core/src/prepare/schemas.rs)
to a captured tool or command. Use an inline JSON document, a file
listed in its package's `assets`, or a resource of kind `schema`
such as `:input` above.
An export from another package must be public and listed in the referring
resource's `dependencies`. A failed binding leaves the operation unavailable.
Packaged helpers use these input and success checks in the
[`json-stdio/v1` exchange](../crates/verona-tools/README.md#one-call-to-a-packaged-helper).

Profile v1 uses JSON Schema Draft 2020-12. Declare a `type` or a type plus
`null`. Write closed records with `additionalProperties: false`, declare
every required property and give arrays one `items` schema. Arguments,
command parameters and rendering contexts require an object. Successes
and outcomes may also be strings or other declared values. For example,
this argument accepts an empty object or a nonnegative integer in `before`.

```json
{
  "type": "object",
  "properties": { "before": { "type": "integer", "minimum": 0 } },
  "additionalProperties": false
}
```

Use `enum`, `const`, numeric bounds, length and item counts. Use local
`#/$defs/…` references only. References can carry annotations. Verona checks
`examples` and `default` during registration. It never fills in a default,
repairs a value or strips an unexpected key. `format` is descriptive.
Optional `x-verona` metadata reports semantic checks as unavailable.
`"x-verona": {"required": true}` refuses registration.

Use at most 256 KiB for both the original schema and its canonical JSON.
When the host embeds a checked schema in a rendering context, this limit
applies separately to each source. The full context contract has the same
expansion limits as the original schema.
Values can use 1 MiB of compact JSON. Both schemas and values can nest
up to 64 levels deep. The compiler budgets 4096 schema visits,
32 levels and 1 MiB across expansions, including unused definitions and
separate checks of annotated subschemas. Schema pointers are at most 1024
bytes. A failure reports up to eight problems and marks any omissions.
Existing MCP schemas and argument repair keep their current behavior.

An embedding host can [bind a native tool input](../crates/verona-core/src/prepare/native.rs)
to a registered name before starting an epoch. Pick a schema subset
supported by the providers eligible for that epoch. The provider sees
only the reachable input, with references expanded. Verona keeps the
original schema and records which keywords the projection removed. If
the subset loses a field, a type, an item schema or a required input,
binding fails.

Both direct and deferred calls must match the original contract from
the request that prompted them. Invalid native calls never reach
`before_tool`. Verona checks any rewritten arguments again before
asking for permission. Neither check repairs native arguments.

## Other harness layouts

New sessions can load project instructions from `.claude/CLAUDE.md` and `CLAUDE.local.md`. An `AGENTS.override.md` takes the place of the ordinary `AGENTS.md` in the same project directory or in `~/.codex`, unless it is blank. An override that Verona cannot read is [skipped with a warning](user-guide.md#understand-startup-warnings). The session then goes without the `AGENTS.md` too, because you chose to replace it. Verona checks each directory from the repository root down to the working directory. It also looks for personal instructions under `~/.codex` and `~/.claude`. The host can override these directories with absolute paths in `CODEX_HOME` and `CLAUDE_CONFIG_DIR`. An empty or relative value is ignored. With `CLAUDE_CONFIG_DIR` set, the user MCP state file is `$CLAUDE_CONFIG_DIR/.claude.json`. The same instruction byte cap applies across sources. [Claude Code configuration directories](https://code.claude.com/docs/en/devcontainer) and [Codex instruction discovery](https://learn.chatgpt.com/docs/agent-configuration/agents-md) describe the upstream layouts.

Headless runs also offer named subagents from the project's `.claude/agents/` directories and the personal Claude configuration's `agents/` directory. The personal directory defaults to `~/.claude` and follows `CLAUDE_CONFIG_DIR`. Verona looks for the project's agent files in the working directory and in each directory above it, up to the repository root. Outside a repository it looks only in the working directory. It reads the subdirectories of each `agents/` directory too, [within limits](user-guide.md#delegate-to-a-child-session). When agent names overlap, precedence runs from project Verona to project Claude, then personal Verona and personal Claude. Among the project's files of one kind, the closest to the working directory wins. Setting `instructions.sources.claude=false` disables discovery of Claude instructions, subagents and slash commands. [Subagent profile format](../crates/verona-commands/README.md#claude-code-compatibility)

Each compatibility source is enabled by default. To disable one, use the effective configuration or a command-line override such as `-c instructions.sources.claude=false`.

```toml
[instructions.sources]
claude = true
codex = true
agents = true
```

| Source | Recognized resources |
| --- | --- |
| `claude` | Claude instruction files, including `.claude/AGENTS.md`; user and project `.claude/skills`, `.claude/agents/**/*.md` and `.claude/commands/**/*.md`; the project-root `.mcp.json` and user `~/.claude.json` MCP configuration candidates |
| `codex` | User `AGENTS.override.md` or `AGENTS.md`, project `AGENTS.override.md`, user and project `.codex/config.toml` MCP configuration candidates, and legacy `.codex/skills` directories |
| `agents` | User and project `.agents/skills` directories |

For skills, each switch applies to both project and user directories. Native Verona skills stay enabled. The first valid manifest for each name wins in [skill discovery order](../crates/verona-skills/README.md#discovery-order).

Run `verona doctor -C PROJECT --json` to see which paths exist, which compatibility instructions a new session would load, and which sources are disabled. A `layouts.instruction` check names every other instruction file or import that a new session would skip or cut. The report lists valid skill manifests by name and path. An invalid manifest produces a path-specific diagnostic. A `layouts.agent` check names each [agent file](user-guide.md#understand-startup-warnings), native or for Claude Code, that a new session would skip or import only in part. It also names each one that is not used because another file has the same name. If `instructions.sources.claude` is off, one such check says that the files for Claude Code are not checked. The layout checks list MCP server names from Codex configuration and from Claude’s user and current-project settings.

Doctor reports one `server.<name>` check after merging Claude’s state file, the project `.mcp.json` and native `mcp.servers` settings in startup order. Either `enabled = false` or `disabled = true` turns a server off. An invalid declaration, such as a non-boolean flag, fails the check, which names the key and the file. If the declaration awaits checkout approval, the check gives a warning instead, because no session uses it yet. If the files of an unapproved checkout would make one of your own servers invalid, its check still says what the server is now. A second check with the same name then gives that warning. A state file that Verona cannot read or parse stops a session and fails the check `servers.claude`. If that file or the project `.mcp.json` is not valid JSON, the message names the line where the parser stopped. Doctor also identifies valid project servers awaiting checkout approval. If the checkout’s own settings turn off `instructions.sources.claude`, no session reads its `.mcp.json`, so doctor does not check it. An entry with only flags or filters that belongs to no server gives a warning. An unapproved declaration cannot hide an active server of the same name. Doctor starts no servers and leaves other projects’ entries and configuration values out of the report.

### Which skills, commands and agent profiles load

Verona checks each project skill manifest, slash command and agent profile before reading it, including files imported from other harnesses. The [startup read rules for instructions](#which-instruction-files-a-session-may-load) apply at every hop of a symbolic link. Verona skips protected paths, files that a [visibility ignore file](#ignore-files) hides or might hide if unreadable, and files for which a `read` rule denies access or requires approval. This also applies when you name a command explicitly. Trusting a checkout or listing a file in `instructions.external_imports` does not exempt a definition.

For example, put `.verona/skills/` in the project's `.veronaignore` to leave those skills out of new catalogs. A skipped definition reserves no name. A personal definition with that name can still load. Your own files outside the checkout are exempt from the read check unless a link leads through the checkout. The directory boundary of each source still applies.

Use `verona commands list` to see which commands load and why others were skipped. `verona doctor` reports the skipped skills and agent profiles.

### Structured question defaults

`ask_user` presents two to four choices and can allow a written alternative. Without a subscribed question client, Verona immediately selects the configured one-based option. With an attached client, it waits until the interactive deadline and uses the same default when the deadline expires. The answer is stored as a session message. Client answers carry the user actor. Defaults carry the harness actor and identify the headless or timeout source. [MCP forms](#answering-an-mcp-form) use the same timeout and require an explicit reply.

```toml
[ask_user]
default_option = 2
timeout_ms = 30000
```

The built-in defaults are option 1 and 30 seconds. Set `default_option` to 1 through 4 and `timeout_ms` to 1 through 86400000. If a question offers fewer choices than the configured number, the fallback returns a tool error. The general tool deadline and session interruption also apply. These settings come from host-owned layers and are frozen in the session.

`verona config validate` and session setup check the final host values of
`[ask_user]` and `[budgets]` after overrides. An error names the full key,
such as `ask_user.timeout_ms`, and the file and line that set it when
available. Validation opens no session.

## Native command and view templates

An embedding host [registers a template](../crates/verona-prompt/src/registry/profile.rs)
with a profile, a resource label, a package revision and the complete set
of declared sources. The command profile sees `params`. The view profile
sees `result`, `invocation` and `presentation`. A missing field fails the
render. Guard an optional field with `is defined`.

```jinja
Inspect {{ params.path }}{% if params.depth is defined %} at {{ params.depth }} depth{% endif %}.
```

Verona expands the text once. If `params.path` contains `{{ other }}`,
those characters appear literally in the output. The command's static
header contributes to its identity. Manuals, schemas and policy stay
outside rendering.

Use `if`, `for`, local macros and literal includes of declared sources.
There is no loader or access to the environment. Use `join` with a
separator, `indent` for indentation and `json` for compact JSON.
Use `~` to join strings. Comparisons, subtraction, division, floor
division, remainder and exponentiation are available. Both profiles
reject `+` and `*`, even on numbers, because these operators can also
build sequences of unbounded size. A final newline is preserved.

Keep all source text and template names within 256 KiB in total.
A root can declare up to 32 includes. Registration limits each expression
or statement to 96 tokens and statement nesting to 24 levels, counting
`elif` branches. A rendering context can use 1 MiB of compact JSON,
32 levels and 65,536 values. Each render has 100,000 units of MiniJinja
fuel, a recursion limit of 32 and a 256 KiB output limit. A failed
render returns no partial text.

### Checked contexts and text helpers

[Bind a checked template](../crates/verona-core/src/prepare/render.rs)
to the command's parameter schema or the tool mode's success schema.
Verona validates the entire context before rendering. The host supplies
`invocation.tool`, `invocation.mode`, `presentation.shown_windows` and
`presentation.omitted_windows`. The omitted count can be `null` when
unknown. Values in `result` cannot replace these fields.

Use `attr_escape` for a double-quoted attribute. It escapes ampersands,
double quotes and angle brackets. Use `fenced` for a Markdown block.
The fence uses three backticks. If the body has a run of three or more,
the fence is one backtick longer than the longest run. Both delimiters
have their own lines. Write the final newline in the template when you
want one.

```jinja
<file path="{{ result.path | attr_escape }}">
{{ result.text | fenced }}
</file>
```

The filters format text. They cannot guarantee valid XML or change
the authority of any content.
