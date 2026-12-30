# Using Verona

Build the CLI from the repository root and check its command-line options.

```sh
cargo build --locked -p verona-cli
./target/debug/verona --help
```

## Try a session without a provider key

Run this example from the repository root on macOS or Linux. A local
fixture plays the model. The real `verona run` reads and edits a meeting
note, finishes a scope and saves the session. The example creates a
private temporary project and a separate Verona home. It runs `git init`
inside the new project so command and instruction discovery stop there,
even if your temporary directory is in another checkout. It gives the child
process a clean environment and a placeholder key for the loopback server.
Building the binary and tests may download dependencies.

```sh
VERONA_KEEP_EXAMPLE=1 cargo test --locked -p verona-cli --test run \
  commands::first_session::inspect_a_finished_command -- --exact --no-capture
```

Look for the printed **Example directory**. The directory is kept after the
test only when `VERONA_KEEP_EXAMPLE` is on, as in `VERONA_KEEP_EXAMPLE=1`.
The example's `update` command asks for two grants, `edit` and
`scope_finish`. They expire when the attempt ends. Its result is `true` when
the edit succeeds. The companion test
`commands::first_session::no_edit_without_the_command_grant` withholds
`edit` and verifies that the file stays unchanged.

### Compare the request with the finished scope

The server has stopped. Stay in the same shell at the repository root and
set `example` below to the printed directory. These commands use
[jq](https://jqlang.org/) and run the reader against the example alone.

```sh
example='/replace/with/the/printed/directory'
bin="${CARGO_TARGET_DIR:-target}/debug/verona"
session=$(jq -er .session "$example/ids.json")
invocation=$(jq -er .invocation "$example/ids.json")
revision=$(jq -er .revision "$example/ids.json")
verona_example_read() {
  env -i PATH=/usr/bin:/bin HOME="$example/home" VERONA_HOME="$example/verona" \
    "$bin" "$@" -C "$example/project"
}
cat "$example/project/meeting.txt"
verona_example_read sessions show "$session"
verona_example_read inspect scopes --session "$session"
verona_example_read inspect context --session "$session"
verona_example_read inspect context --session "$session" --revision "$revision"
verona_example_read inspect invocation "$invocation" --session "$session" --json | \
  jq '.request.body | fromjson | .messages[-1]'
```

The file now names the west gate. The earlier context revision and the
archived request still show the north gate. The current context contains
a scope result in place of the intermediate work. `ids.json` identifies
the invocation that saw the original note and proposed the edit.

### Inspect the local approval observations

```sh
verona_example_read inspect approval-shadow --session "$session" --json | \
  jq '.[0].evaluation | {
    outcomes: [.corpus.cases[] | [.input.action.tool, .outcome, .label.kind]],
    routes: [.report.cases[].assessment.route]
  }'
```

The example's local shadow rule recommends `ask_human` for every
proposal. The command grants and ordinary tool permissions still decide
what runs. No person labeled these cases, so the labels remain
`unadjudicated`. See [decision evaluation](testing/decision-evaluation.md#observe-a-session)
for offline replay. The example measures neither model quality nor cost.

The operating system may eventually clear the temporary files. When done,
delete only the generated `verona-example-…` directory. A live run or
resume uses your configured provider and can incur charges.

## Open the terminal inspector

Run `verona tui -C DIR` from a terminal. Omit `-C DIR` to use the current
directory. Both standard input and standard output must be terminals.
Use at least 60 columns and 18 rows. If the window gets smaller, enlarge
it to continue.

The inspector opens offline. Opening it starts no provider, helper or
session and makes no change to project trust. Press `?` or `F1` for help,
`Esc` to return or `q` to quit while browsing. During a turn, Ctrl-C
requests an interrupt. An idle Ctrl-C exits with status 130.
Pasting text outside an editor runs nothing. Use `verona sessions -C DIR`
to list recordings from the command line.

Use `verona tui --session ID` to open a recorded summary directly.
Press `n` to **Start** a new session or uppercase `R` to
[resume a recording](tui.md#resume-a-recording) at the current head.
After you confirm, live setup can run credential helpers and start
services. Review the project, trust,
model, mode and budget before sending. The [terminal guide](tui.md)
covers inspection and a [disposable live trial](tui.md#try-one-read-only-task).

## List and invoke slash commands

Run `verona commands list` to see available slash commands with their names, argument hints and sources. Add `--json` to inspect the path and origin for each active definition and any definitions it shadows. The built-in `/help` command lists the same registry. Project files take precedence over personal files, and native Verona definitions take precedence over Claude definitions in the same scope.

Use `verona commands invoke /review main` to print the rendered goal for a local `review.md` command. A command name is not empty and has no `/`, `\`, whitespace or control characters, and one leading slash is optional, so `verona commands invoke //review` and `verona run --command "two words"` are usage errors that exit with status 2. `verona commands invoke /review main --json` also prints its template identity, requested capabilities, tool grants, role and result contract. Listing and local invocation work without provider credentials. Embedded clients can register a connected MCP server's prompts in this registry and invoke them by qualified name. [Slash command definitions and runtime](../crates/verona-commands/README.md#list-and-invoke-commands)

For a [typed package command](../crates/verona-commands/README.md#preview-a-package-command),
request an offline preview explicitly.

```sh
verona commands preview @workspace//review:command --packages .verona/packages \
  --placement scope --params '{"path":"src/retry.rs","depth":"quick"}' --json
```

The package directory is relative to the project configuration root. Verona
checks project read access and searches only immediate package directories.
Choose `prompt` or `scope` to match the declaration. The JSON object must
match the command's named inputs. Verona expands the prompt and optional
goal once, even when an argument contains template syntax. Preview starts
no session, loads no manuals and grants no tools. Its output can include
input values. Keep secrets out of command-line arguments.

An embedding host can submit that checked preview with
`SessionHandle::invoke_typed_command`. The host supplies the authenticated
caller and requested placement again, along with any approved tool names.
A different package revision, a model caller, a different placement or a
grant the command did not request stops the invocation. Only explicitly
requested, host-approved grants apply. Other permission checks still run.

A plain expansion enters the conversation as user text. It creates no
scope or grant. For a scoped command, Verona records the exact command
file, named input, caller, rendered prompt and goal. The selected role and
required manual fragments apply in the scope. Manual text stays literal.
A structured result that fails the outcome schema leaves the scope open
for correction. Compaction and retry preserve the goal, outcome contract
and required manuals. Closing the attempt ends its grants, including when
a retry starts another attempt. Replay reads the recorded inputs and text.

The template identity includes an id like `commands/review.md` and a digest of the whole file, including its front matter. Verona checks the id when registering a template and when reading a saved reference. Use a nonempty relative path with `/` separators. Backslashes, empty path segments, `.` and `..` are invalid, so a saved id such as `commands/../review.md` fails even with a valid digest.

Run a template with `verona run --command review --command-arg main`. Repeat `--command-arg` for each argument. A definition without a result contract submits its rendered goal as a user message. A contracted command opens a scope, loads its indexed manuals and uses its optional role while the scope is active. Embedding applications can supply manuals through `RequestPreamble::index_manuals`. A missing manual rejects the command before the scope opens.

Pass `--command-grant TOOL` for each declared tool you approve in this attempt. For a command that requests `scope_finish`, `--command-grant scope_finish` gives standing approval for its own schema-validated finish. Nested scopes still require their own lifecycle approval. Host denials apply, and the grant expires when the attempt closes. With `--output-format json`, a completed command includes its validated `command_result`. A turn that ends before validation exits with status 1 and reports `incomplete`.

## Limit file searches and directory listings

The `glob` and `list` tools accept a positive integer `limit`. By default,
`glob` returns up to 100 paths and `list` returns up to 200 entries. Both
return at most 1,000. A listing goes two levels deep by default. Set
`depth` to 1 to see only the immediate entries or request up to 10 levels.

New sessions lower larger requests to the tool's ceiling. For example,
asking for 2,000 paths can return up to 1,000. The tool descriptions give
the effective defaults and ceilings if your host sets different ones.
Earlier sessions keep the limits in their saved tool definitions and can
reject larger requests. Open a new session to use the updated definitions
and their script bindings.

## Find and rewrite code by structure

Ask the agent to find a call such as `old(value)` throughout a Rust or
Python project. The built-in `grep` tool accepts an ast-grep pattern when
`structural` names a language. The following arguments find calls with one
argument, including calls split across lines. Text in comments and quoted
strings stays out of the results.

```json
{"pattern":"old($VALUE)","structural":"python","path":"src","output_mode":"content"}
```

Use `rust` for `.rs` files or `python` for `.py` and `.pyi` files during
directory walks. A single named file uses the selected grammar directly.
Normal ignore rules, access checks, glob filters, pagination, context and
the multiline file size limit apply. Counts refer to matching lines. Leave
`literal` and `case_insensitive` off.

After reading a matching file, the agent can call `edit` with the same
pattern and reuse captures in a replacement.

```json
{"path":"src/main.py","structural":"python","old_string":"old($VALUE)","new_string":"new($VALUE)","replace_all":true}
```

`$VALUE` captures one syntax node. To preserve a list of arguments use
`old($$$ARGS)` and `new($$$ARGS)`. Nested matches use the outermost node.
Omit `replace_all` to require exactly one match per file. An edit checks
that the file is still current and that both versions parse. It keeps the
file encoding and returns a unified diff. Each file is a separate edit,
subject to the usual approval and write rules. Review the diff and run
the project's tests to check the behavior of the changed code.

Without `structural`, `grep` uses regular expressions and `edit` matches
exact text. `multi_edit` always uses exact text.

## Diagnose a setup

Run `verona doctor` before the first model call or when a run fails during setup. To check a particular project's configuration and storage, pass its working directory. Use the same `-c KEY=VALUE` overrides you would pass to `run`. A named profile can supply the same settings across commands with `VERONA_PROFILE=careful`. Use `verona config watch --json` to follow file edits and see which effective keys changed. [Configuration profiles](configuration.md#named-profiles-and-live-changes)

```sh
verona doctor
verona doctor -C ./example --json
```

Each check names the setting or component it examined. The `home` check shows the home directory Verona uses for its default storage roots and for `~` in permission rules, key file paths and instruction imports, and warns when there is none. A failed credential check suggests the environment variable or credential source to fix. A `proxy` check appears if Verona cannot read the address in a [proxy variable](configuration.md#proxies). Until you correct or unset it, every client that uses a proxy refuses to connect. The command resolves keys locally, including configured host-side helpers, and checks each role against the active offline model catalog, your [data policies](roles.md#data-retention) and the transports present in this build. The `catalog` check says whether that is the saved or the bundled catalog, and warns when Verona passed over a saved one. The `catalog.overrides` check lists what [your `models.json`](configuration.md#your-changes-to-the-model-catalog) changes. The command makes no model requests and prints credential sources without key values. Storage checks cover the project’s sessions, objects and catalog paths, including the object store’s temporary directory. They test existing catalog file access and create and remove a temporary file in each storage directory or its nearest existing parent. If Verona cannot read the Git metadata that identifies the project, such as `.git/config`, commands stop with an error that names the file, and `verona doctor` reports it under `storage.project`. The same holds when Verona cannot find out whether the working directory, or one above it, has a `.git` entry, for example because you may not search that directory. Verona does not go on to a repository further up, because its settings, hooks and trust could be the wrong ones.

Doctor also reads each setting that a session reads when it starts. A setting that stops a session fails a check, which names the key and where it is set, and leaves out the value:

```text
[failed] editing: Invalid value for editing.default at /home/me/.config/verona/config.toml:4:1 (user layer).
  Run verona config validate for the reason, then correct the setting.
```

One report covers all sections. A check stops at the first invalid value that it finds, so correct that one and run doctor again. `[roles]` and `[providers]` share one check. An invalid MCP server fails the check `server.<name>`, which names the key and where it is set. For a server in `.mcp.json` or `~/.claude.json`, it names the file without the line. With an invalid `[instructions]` setting, doctor cannot check the instruction files, the agent files and the MCP servers, so correct that one first.

`verona config validate` stops at the first invalid setting. It gives the reason, which can quote the value. It also checks `checkpoints.ignore_files` and the parts of `[decision]` that a session does not need when it starts. Doctor does not report those.

The command exits with code 1 if a check fails and 0 when every check passes or has only a warning. An unused provider, unavailable OS sandbox enforcement and `session_end` hooks that the CLI cannot run yet are reported as warnings. So is an [entry under `mcp.servers`](configuration.md#mcp-servers) that has only flags or filters and belongs to no server. The command inspects server declarations under `mcp.servers` and in a project-root `.mcp.json` file. A project server awaiting checkout trust produces a warning, also if its declaration is invalid, because no session uses it yet. So does a checkout that would make one of your own servers invalid once you approve it. The same holds for a `.mcp.json` that Verona cannot read. A `~/.claude.json` that stops a session fails the check `servers.claude`. Session startup connects enabled servers.

## Run a prompt

Set `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `GEMINI_API_KEY`, or configure a host credential source for your provider. The default order is Anthropic Messages, OpenAI Responses, then Google Gemini. The default Anthropic model, Claude Opus 5.6, needs 30-day data retention. If your organization has zero data retention, [set a data policy](roles.md#data-retention) first, and Verona uses a model that allows it. Select a provider explicitly with an override such as `-c "providers.priority.global=['google']"`. For an OpenAI-compatible Responses gateway, set `OPENAI_BASE_URL` to its versioned API root, such as `https://gateway.example/v1`.

Run Verona inside the project, or select its working directory with `-C`. The command loads the applicable `AGENTS.md` and `CLAUDE.md` files and registers tools for the filesystem, shell, and nested task scopes. Its headless approver denies calls that require a person's approval.

```sh
verona run "Summarize the test suite."
printf '%s\n' 'Explain how this workspace is organized.' | verona run - --output-format json
verona run -C ./example --permission-mode plan --output-format stream-json "Review the last change."
```

For Google, inspect the selection offline with `verona models resolve main --explain -c "providers.priority.global=['google']"`. Verona reads `GEMINI_API_KEY` by default. You can name another environment variable in `[credentials.google]` in your host configuration. A custom `GEMINI_BASE_URL` must include the API version, such as `https://gateway.example/v1beta`. Use a trusted HTTPS host or a [loopback host](configuration.md#provider-endpoints) for local HTTP testing. The configured host receives the key and prompt.

Verona uses Google's native [streaming GenerateContent API](https://ai.google.dev/api/generate-content). Each request carries the selected history, including function calls and their paired results. The native format lets Verona preserve [thought signatures](https://ai.google.dev/gemini-api/docs/thought-signatures?generate-content=true) on the exact parts that Google signed. Copies and changes of model omit the bound data, so finish an active tool round before switching models. Keep session files private. They contain the conversation and signatures.

The Gemini adapter accepts Verona function tools and checks inline images and PDFs against the [session catalog](roles.md#refresh-the-model-catalog). For a model listed with PDF input, a PDF returned by a tool keeps its filename in the function response. For [parallel function calls](https://ai.google.dev/gemini-api/docs/function-calling?generate-content=true#parallel_function_calling), Verona matches results by call ID and sends them in the model's original order, even when the scheduler finishes them in a different order. It rejects linked media, Google-hosted tools, provider-specific extra fields and requests to force single-call turns during request preparation.

Pass `--attach` for each file, directory, line selection, or HTTP(S) URL to include. For example, `verona run --attach 'src/main.rs#L1-L30' --attach tests/cases "Review the implementation against the test cases."` submits the prompt followed by both attachments in that order. A URL attachment must connect within 10 seconds and finish downloading, redirects included, within 30 seconds. Verona records the selected content and its source when accepting the message. Later invocations reuse those bytes even if the source changes. Images and PDFs retain their native form for compatible adapters. The source label identifies a truncated preview.

When Verona reads the entire file or HTTP response, the attachment receipt records its BLAKE3 digest in `source_digest` as 64 lowercase hex digits. The digest covers the original bytes even if the model sees only selected lines or a shortened preview. Directory listings and sources cut at the read limit have a null digest.

Anthropic Messages, OpenAI Responses and Google Gemini check image and PDF attachments against the selected model's [catalog entry](roles.md#refresh-the-model-catalog). Verona rejects an unsupported attachment before sending the request. For example, run `verona run --attach diagram.png --attach design.pdf "Compare the diagram with the design."` with a model that accepts both inputs. Anthropic accepts JPEG, PNG, GIF and WebP images. Inline PDFs must be readable and unencrypted. Verona compares media types without regard to case or parameters, so an image typed `image/PNG` counts as PNG. The Anthropic adapter sends the lowercase type that the Messages API lists, such as `image/png`. Other adapters send the type as it was recorded. Uploaded Anthropic file IDs and HTTP(S) media sources are also available to engine clients.

For Anthropic, a 200k-context model accepts up to 100 images and 100 PDF pages across a request. The 1M-context models accept up to 600 of each. Earlier messages and tool results count toward those limits. The adapter checks a 10 MiB base64 limit per inline image, an 8,000-pixel maximum side (3,000 pixels when the request contains more than 20 images), and a 128 MiB limit on the encoded request. The CLI attachment resolver reads up to 5 MiB per source and records when it omits an oversized media body. Linked or uploaded media is checked by the provider when it resolves the reference. [Anthropic vision](https://platform.claude.com/docs/en/build-with-claude/vision) · [Anthropic PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support)

An engine host can report a workspace change with `SessionHandle::notify(Notice::FileChanged { path, change })`. The session records that observation immediately and inserts the harness-labelled notice after any outstanding tool results, before preparing the next invocation. An idle session keeps the notice for its next turn.

The default text output prints the final model reply. If standard output is a terminal, Verona shows [control characters](#text-that-could-control-your-terminal) in the reply as escapes. A file or a pipe gets the reply's original bytes. JSON output includes the session ID, status, final text and any turn error. If a turn stops during compaction or after a local tool call without a final answer, the text is empty. A refusal or partial reply to you can still appear when the turn fails. Check the exit code or JSON status.

Stream JSON writes one client event per line as it arrives, including live output deltas, internal compaction and text accompanying tool calls. Use the session ID to inspect the recorded run. Logs go to standard error or the file selected by `--log-file`. Command errors still go to standard error. In the text and JSON formats, so does each notice for you, in a line that starts with `verona run:`. Examples are [why login capture failed](configuration.md#find-out-why-login-capture-failed) and the warning that a [budget](#set-spending-and-time-limits) is nearly used up. Verona prints a notice once, when it comes. Resuming a session does not print the earlier ones again. In stream JSON a notice is an event of type `notice` on standard output instead.

To require JSON, pass a self-contained JSON Schema file. Relative paths resolve from the run's working directory. For example, save this contract as `count.schema.json`.

```json
{"type":"object","properties":{"count":{"type":"integer","minimum":0}},"required":["count"],"additionalProperties":false}
```

```sh
verona run --output-schema count.schema.json "Count the integration tests."
```

The default output is the validated JSON value. With `-o json`, the result envelope includes that value in `structured_output`. With `-o stream-json`, the event stream includes every model attempt and the process exit code reports whether the run met the contract. Verona uses native structured output for supported model and schema combinations. The engine checks every final answer against the original schema, including constraints enforced locally. A mismatch allows up to two correction requests within the run's iteration limit. Set `--schema-retries 0` to validate once. An exhausted run exits with code 1. The text and JSON result formats only publish a final value after it passes validation.

The schema covers only the answers of the session that the command starts. Verona still checks them after the session delegates work, and after you resume it. A [child session](#delegate-to-a-child-session), at any depth, answers its parent in any form. A child that an earlier version of Verona started with the schema keeps it.

Choose another configured role with `--role`, override its model with `--model`, or pass a configuration override such as `-c providers.anthropic.roles.main.effort=low`. The CLI reads credential helpers from host-controlled settings. A project's own permission settings can restrict a headless run. Use your user or personal settings, or an explicit command-line option, to grant additional access.

`--model` takes the model's id alone, such as `gpt-6.2-astra`, not the `openai/gpt-6.2-astra` form that `verona models list` prints. It also takes an [alias](configuration.md#your-changes-to-the-model-catalog) of yours. Verona uses the first provider in the role's priority order that has the model in the catalog and can serve the role with it. If each of those providers is refused, the error gives every reason, such as a missing key or a [data policy](roles.md#data-retention) that rules out the model.

If the catalog lists the model under none of the providers in the order, a role with requirements, such as `main`, refuses it, and a role without requirements sends it to the first available provider. If that provider's [data policy](roles.md#data-retention) rules out the model, the run stops with that reason and no other provider gets the request. In every other case the refusal says which of these applies:

- You passed a provider and an id that the catalog has together. The error gives the id to pass alone.
- The catalog does not know the model. `verona models refresh` may add it, unless your [`models.json`](configuration.md#your-changes-to-the-model-catalog) removes it.
- Providers outside the order have the model. The error names those that Verona has a transport for.
- Verona has no transport for any provider that has the model. A refreshed catalog lists many such providers.

Without `--model`, Verona tries each provider in the order with the model that the configuration names for the role, and then does the same for the roles it falls back to. If no provider can serve the role, the error gives the reason for each one it tried, such as a model that the catalog does not know. It mentions a missing key only for a provider that could serve the role with one. If you have refreshed the catalog before and it lacks one of those models, the error suggests `verona models refresh`.

Verona removes its built-in provider credential variables and configured credential-variable aliases from child commands. Tool output, including structured results and spilled text, is checked for known provider credentials before it enters the journal or the next model request. Log sinks replace those values with `[REDACTED]`.

When a tool result is too long, Verona saves the full text and shows the model the beginning, the end and a `spill:` handle. The model can use `read_spill` with a handle from this session, a byte offset starting at zero and a positive byte length. Pages contain whole UTF-8 characters and at most 32 KiB. If the offset falls inside a character, the error gives the byte offset to retry. To continue, add the number of bytes returned to the offset. An offset at or beyond the end returns an empty page.

A completed turn exits with code 0. A setup error, model failure or iteration limit exits with code 1. Invalid command-line arguments exit with code 2. Press Ctrl-C to interrupt an active turn and wait for cleanup before the command exits with code 130. A turn that already finished retains its result. The exit code is the same if nobody reads standard error any more, for example because the program that read it has ended. If the run cannot write to standard output, it exits with code 1, and the error names the session that it saved, which you can [resume](#find-and-resume-a-session). If the turn had failed too, a line before that error says why. With `-o stream-json`, this also interrupts a turn that is still active.

Ctrl-C before the turn starts also exits with code 130, and prints no result. Verona first stops a running credential helper, the sandbox check and the MCP servers it has started. While it resolves credentials, it waits up to 30 seconds for a step that it cannot stop, such as an OAuth token refresh. Press Ctrl-C again to end that wait. Other work can delay the exit by at most 5 seconds. `verona doctor`, `verona models roles` and `verona models resolve` treat Ctrl-C the same way.

Use `verona models resolve main --explain` to see why the headless runtime selected a model. Use `verona models list` to browse the active offline catalog. [Roles and model selection](roles.md)

`verona models refresh` updates the catalog for new sessions. After an upgrade that brings a newer catalog, new sessions use that one until you refresh again. Role resolution and OpenAI requests use it to check reasoning support. Anthropic, native OpenAI and Google Gemini requests use it to check image and PDF support. Anthropic also uses it to set the image and page limits for the whole request. A resumed session keeps its original catalog, whether `verona sessions resume`, `verona serve` or an ACP editor reopens it. A [new child](roles.md#children-of-a-resumed-session) that it starts uses the current one. [Refresh the model catalog](roles.md#refresh-the-model-catalog)

For text files, `read` returns numbered lines. If the byte limit stops a page early, use the `offset` in the notice to continue at the first omitted line. The notice about shortened lines and the structured `lines_cut` count cover only the lines shown on this page. A read is complete only when it returns every line in full.

Use `read` or `view_image` to inspect a local screenshot. Both accept a file path and return an image preview. Verona recognizes PNG, JPEG, GIF, WebP, BMP, TIFF and ICO, including extensionless images with a recognized signature. It displays the first frame, applies the recorded orientation, and resizes oversized images proportionally. The preview has a longest side of at most 1,568 pixels and at most 3.5 MB of encoded image bytes before base64. Source files are limited to 64 MiB and decoded pixels to 192 MiB. `view_image` checks both its named permissions and the file's read permissions.

For PDFs, `read` interprets `offset` as the first page (counting from one) and `limit` as the page count. For example, `{"path":"guide.pdf","offset":4,"limit":2}` returns pages four and five as a PDF. A call can return up to 100 pages from a source up to 32 MiB and 4,096 pages. A partial PDF contains the selected page artwork and the fonts, forms and images it uses. Interactive annotations, attachments and document metadata are omitted from partial reads. A provider without native PDF input gets extracted text from the selected pages. A scan without a text layer reports that no extractable text is available.

Verona prepares saved tool results for each model request. If the model supports image input through its adapter, Verona sends the preview as an image. Otherwise the model receives a text notice explaining that it cannot accept images. Text-only Chat Completions models also receive this notice when a tool returns an image as a named file. Images you attach directly still go through the adapter's usual validation.

When the provider limits the total media in a request, Verona reserves space for user attachments, then gives the newest tool results priority. PDF results that exceed the remaining budget become extracted text for that request. Images beyond the limit get a notice that names the media limit. The saved tool results keep their original media for later requests.

For Jupyter notebooks, `offset` and `limit` select cells. The tool returns source and recorded outputs in file order, including stream text, errors, display results and PNG or JPEG images. Each read includes up to 20 image previews within a shared 3.5 MB budget. When images are omitted, the result gives the count and includes their plain-text captions when available. Notebook reads support nbformat 3 and 4. They display saved results without executing cells.

### Provider errors and retries

When a provider rejects a model request, Verona looks first for an error code it knows in the response. Without one, the HTTP status decides how the error is reported and whether Verona sends the request again:

| Status | Reported as | Retried |
| --- | --- | --- |
| 401, 403 | Authentication error | No |
| 408 | Network error | Yes |
| 429 | Rate limit | Yes |
| 503, 529 | Provider overloaded | Yes |
| 409, 500, 502, 504 and any other 5xx | Provider error | Yes |
| 501, 505 | Invalid request | No |
| 400, 404, 413 and any other status | Invalid request | No |

An `x-should-retry` response header replaces the Retried column. With `false`, Verona does not retry the request but still reports the error as the table shows. With `true`, it retries a status that it otherwise would not, and reports an overload. The header does not change a 401 or 403 and never causes a retry of a 402 or of a redirect. Verona [follows no redirect](configuration.md#provider-endpoints) from a provider. Verona does not read it from Bedrock.

A failed connection, a timeout or a response stream that breaks its protocol is also retried. Verona makes at most three attempts for one request. If a rate limit or an overload names a delay, Verona waits that long, or gives up when the delay is over 60 seconds. It does not retry once part of the answer has arrived.

These rules are the same for every provider, but a provider can give a code, a message or a status its own meaning. For example, OpenAI reports a spent quota with status 429, and Verona does not retry it. Anthropic uses 402 for a billing problem, which Verona reports as an authentication error. A known error code also wins over `x-should-retry`, except that `false` still stops a retry. The source documents the [shared rules](../crates/verona-provider/src/error.rs) and the codes for [Anthropic](../crates/verona-provider-anthropic/src/error.rs), [OpenAI, Azure and Open Responses](../crates/verona-provider-openai/src/error.rs), [Chat Completions](../crates/verona-provider-compat/src/chat.rs), [Gemini](../crates/verona-provider-compat/src/gemini.rs), [Vertex](../crates/verona-provider-cloud/src/vertex.rs) and [Bedrock](../crates/verona-provider-cloud/src/bedrock.rs). When the retries run out, a role can [move to another provider](roles.md#runtime-provider-health). When `x-should-retry: false` stops a retry, the role can move at once.

### Diagnose provider requests

Set `VERONA_LOG=verona_provider=debug,verona_provider_anthropic=debug`
to follow retries and Anthropic Messages requests. Retry events report
the attempt number, the delay in nanoseconds and its source, or the
reason for stopping. When Verona knows that another attempt cannot help,
such as after a spent quota, the reason is `NotRetryable`. When a tool
call's own time limit stops its request, there is no such event. A
partial server-sent event gets a separate diagnostic.

Messages diagnostics show the fixed `v1/messages` operation, a reviewed
model label or `unknown`, the HTTP status when available and a failure
category on errors. They omit the request URL, headers, body and error
text. A present upstream request ID becomes a `tag:` value that links
events in this process only. If correlation is unavailable the field is
redacted. A missing ID leaves the field out. Development disclosure keeps
these protections.

### Model-specific tool definitions

An SDK tool can implement `Tool::variants` to supply a description and input schema for each model family. Every presentation uses the same qualified tool name, implementation and permissions. Verona chooses the longest registered family matching the model ID on a hyphen boundary after any provider prefix and any platform prefix. For example, `gpt-oss` takes precedence over `gpt` for `openai/gpt-oss-120b`, and `claude` matches the Bedrock inference profile `us.anthropic.claude-sonnet-4-6`. ChatGPT and OpenAI’s numbered reasoning models can fall back to the `gpt` family. Models without a matching variant receive the tool’s default definition.

The epoch stores the registered alternatives. Each invocation’s `model_config_ref` records which presentation it used in `tool_variants`, keyed by qualified tool name. A null value means the invocation used the default for that tool. The stored request contains the exact description and schema sent to the provider.

Verona checks each tool call’s arguments against the input schema that invocation presented, including any model-specific variant, before hooks, permission rules or the tool see them. It repairs strings that hold a JSON object or array, a number, or `true` or `false`, and it drops `null` from optional properties. A repair is kept only when the repaired arguments then pass. The tool runs with the repaired arguments, the model reads a note about the repairs ahead of the tool’s output, and the operation’s authorization lists each repair in `argument_repairs`. Each entry gives the repaired location as a JSON Pointer in `pointer` and the fix in `kind`: `parsed_json_string`, `number_from_string`, `boolean_from_string` or `dropped_null`. The list records no argument values. Verona refuses arguments that still fail without running the tool. The model reads `<tool> was not run:` followed by the reason: where each problem is and what was expected there. A `before_tool` hook that rewrites the arguments is checked again without repairs. An invalid rewrite refuses the call the same way, and the reason names the hook. Scope tools check their own arguments. When an MCP server sends a schema that Verona cannot compile, the call runs unchecked and the authorization records why in `argument_validation_skipped`.

The wording of a call that Verona refuses before it runs depends on the cause. A call refused by a permission decision reads `Permission denied for <tool>: <reason>`. Permission decisions are a deny rule, the permission mode, a declined or interrupted approval, and a change to the permission mode or session controls while a call awaits approval or dispatch. They also include shell network rules and approvals, plan approval, a parent session’s restriction, and a path outside the workspace roots, in a read-only root, matching a protected path or refused by the execution environment. That holds for [every hop of a chain of symbolic links](#where-the-file-tools-may-go). A path that [an ignore file keeps from the agent](#keep-the-agent-away-from-files) is refused this way too. A diagnostic report on a workspace file that the read rules or path policy withhold is one too. Any other refusal reads `<tool> was not run: <reason>`, because no permission would let the call run. Such refusals include an unknown tool and a tool this epoch, invocation or script does not offer. They also include an MCP tool that was removed or changed, a deferred tool that was not loaded, and arguments that do not match the schema. A `before_tool` hook’s refusal, a path or patch that cannot be resolved or parsed, and calls in a response in an order Verona cannot run are refused this way as well. So is an allowed call whose remembered approval could not be saved. In both cases the operation’s authorization and its result record only the reason, in `denial`. For a path that reason has the absolute path, while the agent and clients read the path as the file tools show it. Scope tools word their own refusals.

## Read a web page

Ask Verona to fetch a specific HTTP or HTTPS URL. The `web_fetch` tool selects the main content or a single article where available, removes common navigation and page controls, and converts HTML to Markdown. It labels the page as untrusted web content. Web pages supply evidence and cannot authorize actions.

For a focused answer, ask Verona to use the optional `prompt` argument, such as “Which versions support offline mode?” The [summarizer role](roles.md#summarizing-a-web-page) receives the question and the fetched text in a separate model request. The download, summary and any retries share one tool deadline. The answer goes back to the main conversation as untrusted evidence. If the summary fails or times out, the tool returns an error and keeps the page out of the main conversation.

An outbound request normally requires approval. Use [web fetch domain rules](configuration.md#web-fetch-domains) to allow a documentation host or deny a domain. The tool does not follow redirects, sign in, or run page scripts.

## Search the web

Enable [web search](configuration.md#web-search) in your host settings,
then ask Verona to look something up. A supported model can use its own
search service. Other models can use a configured SearXNG endpoint and
receive titles, URLs and short snippets. Search queries may be logged by
the service. Leave credentials, private code and other sensitive data out
of them. Results are untrusted evidence and cannot authorize actions.

## Set spending and time limits

Set limits in your user or personal configuration, a named host profile, or with a flag such as `-c budgets.session.cost_microusd=500000` (50 US cents). Omitted limits have no ceiling. A zero limit stops before the first dispatch.

```toml
[budgets.session]
cost_microusd = 1000000
tokens = 50000
elapsed_ms = 900000
iterations = 40

[budgets.scope]
iterations = 10

[budgets.child]
iterations = 5
```

Use a `[budgets.scopes."<scope ID>"]` table to change individual limits for one logical scope. Its spending includes nested scope work and every retry of the same goal. Context rewinds and session restarts retain spending. A checkout cannot raise the host's limits. A client may apply a new host configuration with `Session::apply_config`.

Each detached child starts with the tighter of its session limits and the parent's per-child allowance. The reservation preserves this allowance on retry. Child and grandchild work also counts toward each ancestor session and the inline scopes in which it delegated the work. Children sharing a token, cost or invocation ceiling take turns dispatching model requests, including across engine processes. A child's result identifies an exhausted ancestor. Each session keeps its own elapsed clock.

Tokens include input, output and cache usage. Cost uses each contributing session's frozen catalog prices and is measured in whole millionths of a US dollar. Each dispatched model invocation counts once, including a fallback that uses a different model. Elapsed time begins when the session is created or a scope is defined and includes idle time.

The engine records a warning at 80% of each limit, rounded down. `verona run` prints it on standard error, and in an ACP editor it is a message in the conversation. Time warnings arrive during a running request or tool. Token and cost checks use the provider's reported usage, so a single response can cross the limit in one step. If a required price or token count is unknown, the engine stops before spending more. A budget stop cancels pending tool calls, records the reason in the session transcript, and returns `budget_limit` in headless JSON with exit code 1.

## Activate an installed skill

The model can call `load_skill` with a skill's name. Verona normalizes the name to Unicode NFKC, as it does each manifest's name, so a name that differs only in its normalization form loads the same skill; a name that breaks the naming rules is an invalid argument. Verona appends its frozen manual once to the current region and reports the package directory. A repeated activation in the same live context reuses the manual. Closing the region removes its loads. When several skills are requested in one response, the engine settles their native tool results before presenting their manuals.

Use the ordinary `read` tool with a path such as `skill://guide/references/checklist.md` to read a file relative to an active package. Verona resolves the physical file within the frozen package and applies the environment's normal read permissions. Run a bundled script using its recorded package directory and the usual `shell` tool. By default activation grants no file or shell permissions. A host can [preapprove specific skill allowances](configuration.md#skill-allowances) for the lifetime of the activation. [Installed skill activation](../crates/verona-skills/README.md#activation-and-bundled-files)

### Consult a static manual

When a host offers the [matching reader](#read-matching-lines) manual
under the alias `reader`, call `load_skill` with
`{"manual":"reader","section":"windows"}` to read its worked example.
Omit `section` to load the main text and all declared sections.
Use `name` only for an installed skill. Consulting a manual leaves
permissions, tasks and callable tools unchanged.

Two aliases for the same manual share visible text. A whole load after
a section adds only the missing fragments. Guidance inherited from an
outer scope stays visible when the inner scope finishes. Local additions
leave with that scope. A later load can restore a fragment that was
omitted from a request or lost in compaction.

## Work inside a scope

Before the first epoch, the engine records a `policy.selected` event in
each new session, including child sessions. It names the versioned policies
for scope boundaries, approval, signal resolution, result projection,
context pressure and capability loading. An after-edit check records a
separate selection for its repair scope and headline projection. These
records describe how Verona ran. They grant no permissions. Reopening a
session preserves its recorded choices and leaves older history intact.

Engine clients can call `LoopSetup::with_scope_tools` before creating a session to advertise scope operations to the model. Pass a setup with the same tools when reopening the session. Tool permission rules and the session's lifecycle approval mode both apply. Under manual approval the client must answer the lifecycle request. Verona does not ask about a call that it would refuse anyway, such as one with invalid arguments, an unknown attempt handle or a cut that does not exist.

When the advertised `scope_enter` schema includes `skill`, a single call
can open a scope and load a skill for just that task. For example, send
`{"goal":"Check the migration and report incompatible changes.","skill":"guide"}`.
Both `scope_enter` and `load_skill` permission checks apply. The frozen
manual appears after the opening acknowledgment. On successful finish,
the parent sees the result in place of that work. An unknown skill or a
skill already active outside the new scope is rejected. To keep a skill
for the current region, use `load_skill` as usual.

Call `scope_enter` with a goal that includes its success criteria. An optional brief appears with the short attempt handle, and an optional JSON Schema specifies the structured outcome. Ordinary work then accumulates under that attempt. Call `scope_finish` with the narrative or structured result the parent needs. If the result fails the contract, the tool explains the mismatch and the attempt stays open. On success, the selected result replaces the attempt's region in subsequent model requests. Earlier requests and the full attempt remain available in the inspector.

An optional `headline` on `scope_finish` or on a `scope_fold` with a cut
saves one nonblank line alongside the result. For example, use
`"headline": "Fixed the parser's handling of empty files"`. Verona keeps
the exact line in the outcome. A single-attempt closure shows it to clients
in `ScopeClosed.headline`. The parent still gets the result or the trace
selected for a fold. Any structured outcome contract still applies.

Inside an open scope, Verona shows the model which operations are still
outstanding and how close the next request is to the selected model's input
budget. The status reads `fits` below 80% and `soft` from that threshold
through the budget. Without catalog limits it reads `unmeasured`. The status
updates when those facts change. A transport retry uses the same frozen
request, unless it offers [hosted search](configuration.md#web-search) that
is no longer allowed. A finish proposal records the evidence the model saw.

When a scope result selects a trace, subsequent requests show its archived
calls and observations in their original order. The source map links native
items to their original entries. Copied provider-bound reasoning is omitted.
A trace that would split a tool round or repeat an earlier call ID uses its
cached rendering when one exists. A later call leaves earlier trace
placements intact.

The trace shows each selected `scope_note` once, in the order the notes were
recorded, preserving quotes and line breaks. It also reports how many entries
and failed operations were elided. Reopening a session preserves those facts
and counts even when the trace uses its cached rendering. Older notes whose
writer cannot be identified keep their literal text.

Use the other scope tools when the next step changes the direction of the work.

| Tool | When to call it |
| --- | --- |
| `scope_raise` | Report a finding beyond the current goal. The resolver chooses the nearest ancestor with a matching signal hint, then the parent. You can suggest a receiver by its opening handle. If the handle is unknown, the refusal lists the open ones. A signal from the root attempt goes to the user. |
| `scope_succeed` | Revise the current model-created goal while keeping the work already in view. Give the new `goal` with success criteria and any `brief`, `signal_hints` or `outcome_contract` that should apply. To read a goal instead, [give only `attempt`](#read-a-full-goal). |
| `scope_retry` | Make another attempt at the same goal, optionally carrying lessons. Retry the top attempt from its opening, replace a closed attempt's result, or start a fresh try at the head. Replacing a result is refused if the parent has done work since. Your own messages and the status messages that Verona adds do not count. It is also refused if the result is no longer in the context, as after a compaction, and then only the fresh try at the head works. The new attempt starts with what the scope opened with: its skill, or a command's manuals. It also sees the result contract that applies now, even if `scope_succeed` brought it. Permissions granted to the earlier attempt end with it. |
| `scope_rewind` | Call with no cut to request the offered positions. Call again with a returned handle and any lessons to keep. |
| `scope_fold` | Request the offered positions, then give a cut, the retroactive goal and an optional outcome. To show a trace, select tool call IDs from the covered work and note IDs for stated facts. |
| `scope_note` | Save a finding with optional metadata. Its ID remains available after a fold or unwind. |
| `scope_export` | Register an artifact by kind and describe its contents, dependencies, and lifetime. The closing outcome links the attempt's own exports. |

For example, an investigation might narrow from finding a failing test to
reproducing a specific race. An approved `scope_succeed` supersedes the
top attempt and returns a new handle. Its predecessor's grants expire.
The new goal keeps the same parent and working history. A later finish
answers the original `scope_enter` call. Command templates and automated
repair checks keep their own completion criteria. Older sessions retain
the tool list they started with.

Cut handles belong to the requesting operation. The engine checks the selected position against the current context before applying it. The available positions can include scope resume points, named checkpoints, the current user request and the position before a corrected tool call.

The user-request position keeps the latest user message on the selected path. A later harness notice or message from another session leaves that position unchanged. If the path contains no user request, neither tool offers a cut by that name.

When a scope tool cuts the live context, the journal records an estimate in
`context.transition_committed`. The `cost.tokens_billed_again` field counts
previously sent items that lose cache coverage, move with a carried
correction or reappear in a selected native trace. The optional
`cost.bound_content_dropped` list identifies original entries whose
provider-bound content leaves the live path. A zero estimate is explicit.
Older events can lack an estimate entirely. Use `verona usage` for
provider-reported token counts.

### Read a full goal

After a compaction, an open scope that has a brief shows only the brief. The model can read the full goal, with its success criteria, by calling `scope_succeed` with only the attempt’s handle, as in `{"attempt":"a3"}`. The text that shows a brief after a compaction or a retry says so. So does the notice for a goal that is too large to show again.

- The answer is the goal that applies now. If `scope_succeed` revised the goal, use the handle that the revision returned.
- Only a scope that is open in the same session answers. The refusal of a closed or unknown handle lists the open ones.
- The call changes nothing, so it needs no approval by default and also works in plan mode. A rule that asks about or denies `scope_succeed` applies to this call too.
- A long goal is cut like any other tool output, and `read_spill` gives the rest.

Sessions created by an earlier version keep the tool as it was, and their texts do not mention this call.

### Continue under hard context pressure

During a live session, Verona reuses up to 4,096 token counts for unchanged text. This in-memory cache stores only content digests, tokenizer families and counts. Each request still uses the selected model’s budget and current usage calibration. Reopening a session starts with an empty count cache. The byte-length fallback counts directly.

The calibration compares Verona’s own count of the last request to the same model with the input size that the provider reported for it. If the provider counted less, the difference applies only to content that is still in the next request. For example, Verona can count the encrypted results of a hosted web search too high. When a compaction or a closed scope removes them, their correction goes too.

Before dispatch, Verona compares the estimated request size with the resolved model’s input budget. Content that the request leaves out does not count. For example, the results of a hosted web search count only while a provider that can read them answers, not after the session changes to another provider. When the request exceeds that budget, the `compaction` role receives bounded excerpts of earlier work and the current user focus. Verona records the role’s answer in a new epoch, carries anchored inputs verbatim, and continues open scopes with successor attempts. An open attempt’s handle then names its successor. Attempt-scoped grants expire at their original boundary.

Each open scope then shows again what holds for it: its goal, its result contract and what it opened with, which is its skill or a command’s manuals. The goal comes with the attempt’s handle. It is the brief if the scope has one, and the latest goal if `scope_succeed` revised it. With a brief, the text also says how to [read the full goal](#read-a-full-goal). A manual that an outer scope already shows is not repeated. This text counts in the size of the new context. It takes at most half of the room that the carried inputs leave, so that the summary and new work fit too. Goals come first, then contracts, then manuals, and within each of these the innermost scope comes first. Verona leaves out whole what does not fit, and a short notice tells the model. A session compacted by an earlier version stays as it was until its next compaction or retry.

The focus comes from the latest retained message sent by the user. A later reminder or message from another session travels with the rebuilt context without changing that focus. If no user input is present, Verona records a neutral instruction to continue the task and omits the user excerpt.

The journal records the pressure measurement, policy version, estimated rebill and entry IDs behind each summary. Use `verona inspect --session <id> diff revisions <before> <after>` to see which entries an authored summary replaced. An input too large to carry, or a compaction role that cannot produce a fitting text handoff, stops the turn and leaves the previous working context available.

### Find and load deferred tools

In a new session with a deferred catalogue, the model can call `tool_search` with `{"query":"calendar meeting"}`. Verona matches every word against the qualified name and description, ignoring case. An exact qualified name selects only that tool. A query can be up to 256 characters. Each search loads at most three complete definitions in catalogue order, with a combined limit of 64 KiB of serialized definitions. Narrow the query to find a specific tool.

Wait for the search result before using a match. Supported Claude models receive an [inline tool definition](https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages) at a legal system turn. OpenAI Responses uses [client-executed tool search](https://developers.openai.com/api/docs/guides/tools-tool-search) on GPT-5.4 and later GPT models. When a native definition cannot be placed, Verona supplies a manual. Follow it with `call_tool`, for example `{"name":"mcp__notes__archive","arguments":{"id":"meeting-7"}}`.

For a packaged mode, search for its logical name, for example
`{"query":"read.matches"}`. Use the exact spelling in the returned
definition on the next request. The provider may see `read_matches`.
A fallback call in that case is
`{"name":"read_matches","arguments":{"path":"notes.md","patterns":["TODO"]}}`.
The original name remains `read.matches` in the registry, authorization
rules and operation history. A call in the same batch as the search
cannot use the new definition. Loading a manual grants no access.

Before reading the target, Verona checks the `call_tool` envelope, the arguments that name the target and hold its arguments, against the `call_tool` schema. A native mode requires an exact envelope and valid input. For legacy tools, Verona repairs the envelope the same way as the target’s arguments. For example, `arguments` sent as a string that holds a JSON object is parsed. Each envelope repair in `argument_repairs` carries `"envelope": "call_tool"` beside its `pointer` and `kind`, and its `pointer` points into the envelope, such as `/arguments`. Envelope repairs come first, ahead of any repairs to the target’s arguments, which have no `envelope` field. The model reads a note for each set of repairs ahead of the target’s output. An envelope that still fails, or that names a tool this epoch does not defer, reads `call_tool was not run: <reason>`, and the operation records `call_tool` as its name. Once the envelope passes, the operation records the target’s name and arguments, and the target’s arguments are checked against the definition the search loaded. Any later refusal names the target, such as `mcp__notes__archive was not run: the tool is deferred and has not been loaded`.

Both routes use the target’s ordinary permission checks. A load belongs to the current region. It survives a restart on that path and expires when the region leaves context. If the live implementation’s recorded definition has changed, open a new session to use it. Sessions created before tool search keep their original tools.

### Read matching lines

The [bundled reader](../crates/verona-tools/README.md#enable-the-bundled-matching-reader)
defers matching by default. If its definition is missing from the request,
call `tool_search` with `{"query":"read.matches"}`. Wait for the definition
on the next request. Use its exact name with arguments such as
`{"path":"src/retry.rs","patterns":["retry","limit"],"before":1,"after":1}`.

The reader searches for either case-sensitive literal within each line
of one UTF-8 text file. Use 1 to 32 patterns of 1 to 1,024 characters
each. Both context counts default to zero. The result gives inclusive
line numbers, distinct hit lines and the original text. Overlapping
windows merge. For hits on lines 3, 5 and 10 in a ten-line file, the
example returns lines 2–6 and 9–10. The next ordinary `read` still
returns numbered lines.

The pilot examines at most 65,536 lines. The usual file cap applies.
It stops before adding a line that would exceed the selection limits
of 2,000 lines, 100 KiB or the reader's per-line character limit.
A host may lower those limits. An incomplete scan or a source change
leaves later matches unknown. A display can omit windows even after
a complete scan. A matching selection alone never authorizes a
whole-file replacement.

### Defer tool definitions in an embedding

Use `RequestPreamble::assemble_with_deferred(&prompt, &registry, |tool| matches!(tool.origin(), ToolOrigin::Mcp { .. }))` to keep MCP schemas out of the epoch’s preamble. The predicate receives each registered tool, so you can also select individual qualified names. Both assembly methods defer any mode whose declaration requires it.

For native modes, pin the packages and call `RequestPreamble::with_native_mode`
for each registered mode before starting the epoch. Verona refuses incomplete
bindings and name collisions. A mode name over 64 bytes uses its BLAKE3
digest in lowercase hex. Otherwise a dot in a mode name becomes an
underscore for the provider. Verona records the mapping when binding the
mode. The scheduler resolves calls through this record and checks the
request's source map before consulting the live registry.

One fixed index line covers ordinary deferred tools. Eligible native
modes add up to 1,024 bytes of search hints. Each hint gives the full
logical name and includes the description if it fits. Changing the hints
can change the provider's cached prefix. A mode whose name did not fit
remains searchable by its logical name. The epoch keeps complete deferred
definitions and model variants in `deferred_tools()`.

Leave `tool_search` and `call_tool` free for the host. When you use
`assemble_with_deferred`, the loop installs both functions even if your
predicate selects no tools. With `assemble`, a mode declared as deferred
also installs the pair. A child can search only the tools its profile
allows. A child with a deferred tool gets the pair even when the tool
list omits them. The profile's deny-list still applies. If
`NewSession::loads_deferred_tools` is false, build a preamble that
defers nothing.

Older epochs keep their original provider names, search text and load
format on resume. A new epoch records the package revision on each
mode load. If a rebuild changes the revision or replaces a mode with an
ordinary tool of the same name, search again to load the new definition.

For a recorded invocation, `verona_context::tool_catalog::ToolReceipt::read(store, record)` lists the available names, epoch declarations, and definitions mapped to the prepared request. The prepared list includes mapped loads in the sequence, whether delivered as native definitions or manuals. The sent list stays unknown until the provider acknowledges or answers the request. A missing source map also leaves it unknown. [Invocation inputs and delivery evidence](spec/data-model.md#131-working-context-is-not-a-complete-api-request)

For a mode, look up the provider spelling in `ToolReceipt::modes` to get
the qualified name, package label, mode and revision. This records complete
definitions in the prepared request. Check `sent` for delivery. A folded
trace can retain a call and its result without exposing that mode to new
calls. An inherited load remains available until its own region closes.

For MCP, follow the `snapshot.recorded` events for `mcp:<server>` to inspect changes independently of the frozen request. Read each `snapshot_ref` as a `verona_mcp::catalog::Snapshot` to see the definitions offered before filters, Verona’s resource adapters, the enabled local names and cache hints. Use `ToolOrigin::mcp(server).qualify(name)` to compare a local name with the invocation receipt. Session exports retain these snapshots for offline inspection.

### Load capability manuals in an embedding

At startup, headless runs use the first valid Agent Skill for each name. Verona searches from the working directory up to the project root. In each directory it checks `.verona/skills`, `.agents/skills`, `.codex/skills` and `.claude/skills`, in that order. A closer directory wins over any parent. Next come the `skills` directory in Verona's user configuration, then `~/.codex/skills`, `~/.claude/skills` and `~/.agents/skills`. [Compatibility settings](configuration.md#other-harness-layouts) can disable sources or relocate the Codex and Claude user directories.

The model receives skill names and one-line descriptions in a listing capped at 8,192 UTF-8 bytes. The journal's epoch preamble identifies a snapshot of all valid manifests, including the sources omitted by the cap or shadowed by another package. The frozen invocation request shows which text reached that provider. [Skill discovery and snapshots](../crates/verona-skills/README.md)

Use `RequestPreamble::index_manuals` with the session's object store before the epoch starts. Each manual has a name, a one-line description and a full body. Startup requests show the names and descriptions. Look up a name with `RequestPreamble::capability_index` and pass its reference to `Session::change_capability` to add or remove the manual at the current context position. A host can also store a newly created manual during the session and load its immutable reference. [Capability indexes and loads](spec/data-model.md#111-an-index-in-the-preamble-loads-in-the-sequence)

If the epoch pins packages, call `Session::load_manual` with a public
label and an optional section key. `Session::load_imported_manual`
consults a frozen Agent Skill as plain text, even if its description did
not fit the listing. Consulting a skill leaves it available for a later
explicit activation with `load_skill` or `scope_enter`. Only that activation
can request a grant. Both manual methods return the entries they added.
An empty result means the request needs no new entries.

Choose region retention for guidance used in one attempt. After that attempt folds, the next request contains its result and the manual's body leaves the path. Use session anchoring for standing guidance and rederivable retention for trigger-driven rules. During rebuild planning, `plan_hoist` can place repeated loads from sibling attempts in their nearest shared region. The replacement names its sources and keeps the trigger. [Lifetimes and hoisting](spec/data-model.md#112-lifetimes-and-hoisting)

### Recall learned rules from Rust

A host can record a [learned rule](spec/data-model.md#113-learned-rules-and-learned-tools)
with `Payload::RuleCandidateRecorded`. Supply a note containing the stated
fact, its producing attempt, the supporting entries and a reference to a
stored trigger. Cite an entry from the note or link them through the same
invocation or operation. Keep the resulting event reference. It identifies
this candidate in `SessionState::learned`.

Recording a candidate leaves the prompt unchanged. A separate
`Payload::RulePromoted` event must record the user's confirmation or a
harness decision backed by a review note or repeated uses. A review note
cites the candidate event. Repeated uses cite it in original content entries
from at least two different transitions. The host must assess that evidence
before recording a decision. The reducer verifies the links and attribution.

When the trigger fires, pass its reference and the note's decoded JSON string
to `verona_model::learned::load`. If it returns a manual and a transition,
store the manual with `verona_core::capabilities::store_manual` and commit
the transition with the event ID supplied to the load. An active rule needs
no second load. A later cut may remove it, allowing it to load again.
Promotion applies only within the original session. No rule is installed
in another session or added automatically by the CLI.

## Delegate to a child session

In headless runs the model can call `child_spawn` with a task, an optional role and an optional named agent. It receives a `task_id` that belongs to the delegating session. An agent name follows the command name rule, so a malformed `agent` is an invalid argument, while a valid name that no profile has is an unknown agent. `child_send` queues follow-up guidance using that ID, and `child_wait` returns the child's status, final text and any structured result. The parent can continue other work between starting and collecting a child.

Headless runs discover named Markdown profiles in four locations. In precedence order, they are the project's `.verona/agents/`, its `.claude/agents/`, the Verona user config's `agents/`, and the personal Claude `agents/` directory (normally `~/.claude/agents/`, or `$CLAUDE_CONFIG_DIR/agents/`). The first valid profile with a given name wins. Use `-c instructions.sources.claude=false` to disable Claude profile discovery. The selected profile's prompt, model pin and tool ceiling are frozen for that child. An explicit spawn role overrides the profile's role. Nested delegates inherit the tool ceiling, and host permission checks apply when tools run. [Agent profile format](../crates/verona-commands/README.md#named-child-agent-profiles)

The search for the project's profiles starts in the working directory and goes up to the root of the Git repository, or of the linked worktree. It reads `.verona/agents/` and `.claude/agents/` in each directory on the way. Outside a repository it reads only those in the working directory. If two `.claude/agents/` directories have a profile with the same name, the one closer to the working directory wins, [as in Claude Code](https://code.claude.com/docs/en/sub-agents#choose-the-subagent-scope). The same holds for two `.verona/agents/` directories. A profile in any of the project's `.verona/agents/` directories wins over one in a `.claude/agents/` directory, even if that one is closer.

For Claude Code's `agents/` directories, Verona also reads the subdirectories, [as Claude Code does](https://code.claude.com/docs/en/sub-agents#choose-the-subagent-scope). The subdirectory is not part of the profile's name. If two files below one `agents/` directory have the same name, the one that is fewer levels down wins, and then the one whose path sorts first. Claude Code uses only one of them too, but does not document which. The search goes eight levels down and looks at no more than 10,000 files and directories below each `agents/` directory. It does not enter a linked directory. [`verona doctor`](#understand-startup-warnings) names each linked or deeper directory that it leaves out, and the directory where it stops at the limit of files. In `.verona/agents/`, and in `agents/` of the Verona user config, only the files directly in the directory count.

If several paths lead to one file for Claude Code, Verona reads it once. `verona doctor` also names each profile that is not used, because another one has the same name.

A child whose profile names no model runs on the model of its role, which is `child` unless the spawn or the profile says otherwise. A profile for Claude Code can [name a model in short](#the-model-of-a-claude-code-agent).

A child gets the system prompt for the model that it starts on, also when its parent runs on another provider's model. If that model has a [small context window](roles.md#local-server-profiles), the child loads some tools through tool search, as a new session on that model does. If its agent profile lists tools, the prompt describes only those, and the child can load no other tool. A child whose tool list excludes `load_skill`, including a limit inherited from its parent, gets neither the skill listing nor the `skill` argument of `scope_enter`. Verona reads the project instructions, the skills and the Git state for these prompts once for each command, so children on the same model with the same tools share one prompt and the provider can cache it. A child keeps its prompt when you resume it.

To expose these tools in an embedding, call `EngineBuilder::with_child_tools` with the allowed profiles. An empty profile list enables unnamed children. Each new session and each new child gets a copy of the engine's preamble. If a session or a child can start on another model than the one that the engine is set up for, pass a function that builds the preamble for a model to `EngineBuilder::preambles`. The function also gets the tool list of a child, so that the prompt can leave out the other tools.

An engine client can start a child with `Engine::spawn_child(&parent, task_id, task_text)`. Use a fresh `MessageId` for each task and reuse it when retrying the same request. The child starts in the same project with its own journal. It receives the supplied task, the project's preamble and the more restrictive of the parent's permission mode and its own starting mode. Its model cannot read the parent's transcript through the delegation.

A new child requests the `child` role. To select another role, pass a `ChildRole` to `Engine::spawn_child_with_role`. By default the child inherits a snapshot of the parent's model overrides for every role. An agent can pin its own provider and model for its selected role or disable inheritance with `inherit_overrides = false`. The child records each invocation's role, resolved model and selection trace in its own journal. Retry the original task ID with the same text and role selection to reopen it.

Use `ChildSession::handle` to follow the child's ordinary events and answer its permission requests. `ChildSession::send` takes the sender session ID, a stable message ID and the message text. Either session can send to the other. If the receiver is idle, it sees the message on its next turn.

Call `ChildSession::join` to deliver the outcome to the parent's inbox and obtain the child's status, final text, structured output when applicable, and result message ID. Once the child finishes a turn, it records its outcome locally. Reopening and joining the same task delivers the original reply once. A writer crash before the outcome was recorded can leave its status unknown.

If the last allowed turn produces a compaction handoff or calls a local tool, `join` and `child_wait` report the stop reason with empty final text. The handoff and any tool narration stay in the child's history. A final answer that reaches a budget limit still accompanies the stop reason.

`EngineBuilder::child_limits` sets the maximum depth below a root and the number of distinct children a parent can start over its lifetime. The defaults are four levels and eight immediate children. Either cap can disable spawning when set to zero.

### The model of a Claude Code agent

A Claude Code agent file can have a `model` field. Verona reads the [values that Claude Code documents](https://code.claude.com/docs/en/sub-agents#choose-a-model):

| `model` | The child runs on |
| --- | --- |
| `sonnet`, `opus`, `haiku` or `fable` | The newest Claude model of that family that is not deprecated. |
| A full ID, such as `claude-sonnet-5-6` | That model. |
| `inherit` | The model of its parent. |
| No `model` field | The model of the [`child` role](roles.md#built-in-roles). |

**Short names.** Verona looks for the newest model in [the model catalog in use](roles.md#which-catalog-is-in-use) and compares the release dates. So a name can mean another model after `verona models refresh` or an upgrade. A family that the catalog gains gets a name in the same way. An [alias](configuration.md#your-changes-to-the-model-catalog) that you give an Anthropic model is a short name too, and wins over the family. To stay on one version, write its full ID. Claude Code differs here: if the parent runs on an older model of the family, it uses that one for the child. Verona still uses the newest.

**`inherit` or no field.** With `inherit` the child runs on the provider and the model that asked for it, even if that is not a Claude model. If a child starts another child, the first child is the parent. The child takes only the model from its parent. Claude Code also gives it the effort level that you picked for the session, and Verona does not. Without the field, Claude Code also uses the parent's model, but Verona uses the `child` role. By default that role has a mid-sized model, so the child of a session on Claude Opus 5.6 runs on Claude Sonnet 5.6. Write `model: inherit` to keep the parent's model.

**The same rules as for a full ID.** A short name and a full ID always mean a model from Anthropic. If the model cannot run, the child fails and `child_wait` gives the parent the reason. Verona never uses another model or provider instead. This happens in these cases, among others:

- You have not set up Anthropic. The agent stays in the list, but it cannot run.
- Your [data policy](roles.md#data-retention) rules out the model. With `retention = "zero"`, `opus` and `fable` fail as long as the newest model of the family needs data retention. Write the full ID of a model that needs none, or add the newest one to `zero_retention_models` if Anthropic has approved your organization for it.

A child with `inherit` follows your current data policy too. A [cost limit](#set-spending-and-time-limits) counts the prices of the model that the child runs on, whichever way the file names it.

**Other names.** Verona skips a file with any other name, such as `best`. `verona doctor` [lists the file](#understand-startup-warnings).

## Resume after a writer stops

In the [terminal inspector](tui.md#resume-a-recording), select the
recording and press uppercase `R`. Confirm the project and session to
resume at the current head. An older inspection pin stays read only.
Check recovery before composing a new message.

Only one engine can write a session at a time. During normal operation the engine releases the writer lock once the last handle and its active work finish, even if another process is starting. Leave the lock file in place. Its presence alone does not indicate a running writer.

Engine clients reopen a session with `resume_session`. The engine acquires its writer lock, replays the journal, and records what it can establish about interrupted work. A tool that was requested but never started is cancelled. A tool that was running has an unknown external outcome. Inspect its effect before deciding whether to repeat it. Earlier completed operations keep their recorded results.

The next model request includes an answer for each call in an interrupted round, including siblings that never started. Recovery itself makes no tool calls or provider requests. A new user message continues the session.

A process that is killed while it creates a session can leave a file in the project's `sessions` directory that holds no session yet. `verona run`, `verona usage`, `verona sessions list` and `verona inspect` pass over it, unless you select it with `--session`. The session had accepted nothing, so nothing is lost. Verona leaves the file in place, because another process may be creating a session there at that moment. If one of these commands looks through the sessions and cannot read a file for another reason, such as damage, it stops and names the session.

If you select such an unfinished session with `verona inspect --session` or `verona sessions show`, the command says that the session has no events. For a file that it cannot read, it gives the reason. Both messages name the session and its file.

Several Verona processes can start in a new project at the same moment. If one is killed while it creates `catalog.db`, the project's index of its sessions, the file can stay behind without contents. `verona sessions list`, `verona sessions resume --latest` and `verona inspect` then find the sessions through their own files, and the next `verona run` uses the index as usual.

## Find and resume a session

`verona sessions` lists sessions in the current project, most recently used first. Use `-C DIR` to choose a project. Listing and showing a session work offline with read-only storage access.

```sh
verona sessions list --status active --limit 10
verona sessions list --title release --json
verona sessions show "$SESSION_ID"
verona sessions resume "$SESSION_ID" --prompt "Continue reviewing the release notes."
printf '%s\n' 'Summarize the remaining work.' | verona sessions resume --latest --json
```

A resumed turn uses the existing session ID, recorded controls, model settings, attachments and history. It runs in the directory selected with `-C`, or the current directory. The current host supplies transports, credentials and tool execution. A session whose model was chosen with `--model`, or later by a client, can use only the provider recorded with that choice. Any other session can use each provider in its recorded priority order. If no provider that it can use has a key, the error says which environment variables and other sources Verona checked. `--latest` chooses the most recently used active session. Sealed sessions remain available to inspect. The command accepts a prompt through `--prompt` or standard input and uses the same text and JSON result formats and turn exit codes as `verona run`.

After a network, overload, quota or server error, a session does not call the provider again for at least 30 seconds. This [cooldown](roles.md#runtime-provider-health) also applies when you resume the session, with one exception. After a network failure you do not have to wait. Fix your network and resume the session. If no other provider can serve the role, Verona calls the one that had the network failure, or the one whose cooldown ends first if there are several. If that call fails too, you get its error.

After another error, such as an overload, the cooldown lasts its full time. If no other provider can serve the role, the turn fails. The error names each provider and its reason, such as a missing key or the time in UTC when its cooldown ends:

```text
verona run: no provider can serve role `main` or its fallbacks: anthropic: unavailable (overloaded on invocation inv_00000000000070008000000000000001 in session ses_00000000000070008000000000000000, cooling down until 2026-12-24T20:22:55Z); openai: unavailable (no credentials for provider `openai`; checked environment variable OPENAI_API_KEY, credential store, OAuth account); google: unavailable (no credentials for provider `google`; checked environment variable GEMINI_API_KEY, credential store, OAuth account)
```

Resume the session again after that time. A new `verona run` does not wait for the cooldown of an earlier one.

The resumed session keeps the system prompt, instructions and tool definitions that it recorded. A change to your settings can still [turn off its web search](configuration.md#web-search). A new [child session](#delegate-to-a-child-session) that it starts gets its prompt, instructions and tools from your current files and configuration instead, for the model that the child starts on, as a child of a new session does. The child's permission mode is never wider than that of the resumed session.

## Confine the local shell

On macOS and Linux, install the optional worker from the same trusted
checkout as Verona. Choose an installation directory outside all workspaces
where the agent will run.

```sh
cargo install --locked --path crates/verona-sandbox/nono --root "$HOME/.local"
```

Update Verona and the worker together. This version uses worker protocol
v3 for shell calls and direct execution of packaged helpers. Startup
refuses a worker that still speaks v2.

In your personal configuration, set the absolute path to the installed
executable. Replace the example with your actual home directory.

```toml
[sandbox]
enabled = true
worker = "/home/me/.local/bin/verona-nono"
```

`verona doctor` checks the configuration without launching the worker.
Session startup probes the OS in a clean child. A missing worker, unsupported
platform or failed policy stops execution. Linux requires Landlock ABI 3 or
later. macOS uses Seatbelt. Project configuration cannot disable this setting.
Leaving the section out keeps the existing approvals-only behavior.

The ordinary shell approval rules still apply. Plan mode refuses shell calls.
In default, accept-edits and bypass modes, each permitted command runs under
`/bin/sh -c` with the **entire working directory selected at session startup**
as its single writable root. A tool's `cwd` selects a subdirectory, without
moving that boundary. The worker can read standard system binaries and
libraries, plus the system TLS configuration file `/etc/ssl/openssl.cnf`
when present. It sets `PATH=/usr/bin:/bin` and skips login environment loading.
Keep secrets, the worker and private session data outside the writable tree.
Use a dedicated workspace without shared hard links or mounted data.

This setting covers the local shell tool. Hooks, MCP servers, language
servers and other programs launched by the host have separate trust controls.
The worker blocks direct IP sockets by default. Linux also requires seccomp
for this restriction. Reinstall the matching worker when upgrading to the
version with proxy support. The startup probe rejects older workers.

### Allow a domain for one shell command

To let a command retrieve public HTTPS content, add exact lowercase DNS
names to your personal sandbox settings. The workspace must leave `/tmp`
outside its writable root so the host can keep the socket private.
Begin a new session to expose the optional `egress` argument. An existing
epoch keeps its recorded tool schema.

```toml
[sandbox.network]
"docs.rs" = "allow"
"www.rust-lang.org" = "ask"
"internal.example" = "deny"
```

An unlisted name is denied. Rules cover exactly one domain, including when
the shell permission mode is bypass. The ordinary command permission still
applies. An `ask` from either layer requires an interactive answer covering
both the command and the domain. A timeout, headless fallback or change of
controls during the review gives no access. Approval expires with the call.

The following shell tool input requests the first domain.

```json
{
  "command": "curl -qfsS --unix-socket \"$VERONA_PROXY\" http://docs.rs/",
  "egress": "docs.rs"
}
```

The local HTTP request travels over a temporary Unix socket. The host
forwards only the GET or HEAD method, path and query to the approved domain
over HTTPS on port 443. It pins the resolved addresses and refuses private
and special-purpose addresses. It drops client headers, refuses redirects
and tunnels, and returns the status and up to 1 MiB of response data.
A larger response fails. Each command gets at most 16 serial connections,
one request per connection and 10 seconds per connection. Without
`egress`, the command gets no proxy. Use a client with Unix socket support.

An approved host can receive information in a URL. Only approve a command
whose data you intend to send. Treat results as untrusted. The proxy does
not isolate local IPC or other processes running under the same account.
In particular, the Linux network filter leaves Unix sockets available.
Use an isolated environment if the workspace or machine exposes local
services that can act on the command's behalf.

Run the following from the checkout to exercise the OS policy with a
temporary test workspace, system curl, a local model and a loopback origin
fixture. [Bazel](build.md) builds its own copy of the worker.

```sh
bazel test //crates/verona-sandbox/... //crates/verona-cli:sandbox_with_worker_test
```

The [comparison](../crates/verona-sandbox/tests/comparison/README.md)
records the platform tests and the rationale for building nono separately.

### Review one denied write

To allow a person to approve one retry, install the current worker and set
`retry_write_root` in the host's `[sandbox]` section. Use the absolute path
of an existing, dedicated output directory outside the workspace. It cannot
contain the workspace or the worker. Leave this setting out to disable
retries.

```toml
[sandbox]
enabled = true
worker = "/home/me/.local/bin/verona-nono"
retry_write_root = "/home/me/reviewed-outputs"
```

An unsuccessful shell command that reports “Permission denied” or
“Operation not permitted” can trigger a question in an interactive session,
such as a client connected to `verona serve --stdio`. These diagnostics are
only hints. The command cannot choose or change the proposed directory.
A command that requested `egress` never receives a write retry.

Read the command, working directory and proposed grant before answering.
**The entire command runs again.** The first attempt may already have made
changes. Approval gives the command and its children read and write access
to the whole named directory for that retry. Keep credentials, private data
and unrelated files out of it.

Only a live answer authorizes the retry. A shell allow rule or bypass mode
still requires that answer. Headless runs keep the original failure. A
changed directory or a change to session controls invalidates the pending
request. The journal records the original failure, a distinct retry
operation and the grant that expires when the retry settles. A later
command needs its own review.

## Run shell tools in a container or micro-VM from Rust

On Unix, a host application can pass a `verona_exec::mounted::MountedEnvironment` to the usual tools. Select a trusted, preloaded Linux image with `/bin/sh` and `/usr/bin/env`. Install the local runtime separately. The standard CLI still uses the local environment.

```rust
use std::sync::Arc;
use verona_exec::mounted::{MountedEnvironment, Runtime};
use verona_exec::shell_tool::SharedEnvironment;
use verona_model::id::{IdGen, OperationId, SystemIdGen};
use verona_tools::context::{EnvironmentHandle, ToolContext};

let runtime = Runtime::Docker {
    executable: "/usr/local/bin/docker".into(),
    socket: "/var/run/docker.sock".into(),
    user: None,
};
let env: SharedEnvironment = Arc::new(
    MountedEnvironment::new("/work/project", runtime, "alpine:3.20")?
);
let operation: OperationId = SystemIdGen.next_id();
let context = ToolContext::new(operation)
    .with_environment(EnvironmentHandle::new(env));
```

For a micro-VM, select `Runtime::Microsandbox { executable, home }` with the absolute `msb` path and an existing private `MSB_HOME` containing the image. Verona runs `msb` without your registry credentials, so that home must hold an image that was pulled without credentials or imported with `msb load`, for example from `docker save`. [Test the container and micro-VM backends](#test-the-container-and-micro-vm-backends) shows how the tests prepare theirs. On macOS, use a short home path to leave room for Unix socket names. For Docker, use the local daemon socket path without a URL prefix. Keep executables, sockets and runtime state outside the workspace. When the host configures custom provider credential aliases, pass the resulting `SecretEnvironment` to `with_secret_environment`.

Each command gets a fresh guest with external networking and image pulls disabled. Verona mounts the entire workspace **read-write** at its canonical path. A guest can change any mounted file, including hidden files. Use a dedicated project directory with no sensitive files or host sockets. The root must be a UTF-8 directory other than `/` and cannot contain commas, colons, double quotes or line breaks. Host file tools and guests see the same writes immediately. Only mounted files persist between commands. Concurrent commands share these files, so use separate worktrees for independent edits.

Docker uses the calling process's effective UID and GID by default so commands can edit caller-owned files and create files with matching ownership on Linux. Use a workspace writable by those IDs. For [Docker user namespace mappings](https://docs.docker.com/engine/security/rootless/uid-gid-mapping/), set `user: Some((uid, gid))` to the numeric guest IDs that map to the intended host user. For example, rootless Docker maps guest `0:0` to the daemon user's IDs. Choose this in trusted host configuration.

Startup counts toward the command timeout. Verona finishes any pending guest creation before removing it and waits for removal on cancellation. If removal fails, Verona retries the removal once. For Docker, a fresh check can also confirm that the guest is gone after a lost reply. An unconfirmed cleanup reports the guest name. Cleanup can therefore take longer than the timeout. Dropping the call requests cleanup on the running Tokio runtime. Keep it alive to finish. An unavailable runtime fails the call. No command falls back to the host.

### Test the container and micro-VM backends

The [end-to-end tests](../crates/verona-tools-fs/tests/mounted.rs) use Docker CLI 29.8.2 or [microsandbox 0.9.0-rc.2](https://github.com/superradcompany/microsandbox/releases/tag/v0.9.0-rc.2) and the same Alpine 3.20 image in each runtime. Linux CI runs both tests, the microsandbox one on a runner with KVM enabled. GitHub's Apple Silicon runners cannot run nested virtual machines, so neither test runs in macOS CI.

Run `just test-docker` for Docker, as a user other than root. Set `VERONA_TEST_DOCKER` to the client's path if it is not on `PATH`, and `VERONA_TEST_DOCKER_SOCKET` if the daemon's socket is not `/var/run/docker.sock`. Run `just test-kvm` for microsandbox, on x86-64 Linux with read and write access to `/dev/kvm`. [Bazel](build.md) downloads the pinned microsandbox release.

Bazel pulls the pinned Alpine digest through Google's Docker Hub mirror, `mirror.gcr.io`, so Docker Hub's limits on anonymous pulls cannot fail the job. Each test loads that image into its runtime. Verona runs `msb` with a fresh home directory and no registry credentials, so `msb` only serves it an image that was pulled without credentials or imported with `msb load`. The microsandbox test imports the image with `msb load --tag alpine:3.20`.

## Where the file tools may go

The built-in file tools work inside the workspace roots, and the shell tool
starts its commands there. Some paths inside the roots are protected as well.
The tools can read `.git/` but not write to it. They can neither read nor
write common credential files, such as `.env`, `*.pem` and anything under
`.ssh/`. Shared templates such as `.env.example` are not protected.

A symbolic link cannot lead a tool around these limits. Verona follows the
links in a path one at a time and checks each name the path has on the way:
the path as written, the name each link gives it, and the file it finally
leads to. It also checks where each link is and where it leads. So Verona
refuses all of these:

- A link to a protected file or to a file outside the workspace.
- A chain of links that passes through a protected path, even when it leads
  back out to an ordinary file. If `notes` is a link to `.ssh/notes`, and that
  is a link to `docs/notes.txt`, the tools can neither read nor write `notes`.
  Through `.git/`, only a write is refused, because the tools can read
  `.git/`.
- A chain of links that leaves the workspace and returns, even though the file
  is in the workspace.
- A link that has a protected name itself, such as a `.env` that is a link to
  `config/dev.txt`.
- A path that goes through more than 40 links, such as a loop of links.

A deny or ask rule for a path applies in the same way, when it matches any
name the path has on the way. An allow rule has to match the path as written
and the file it leads to, and says nothing about the names in between.

Links that stay inside the workspace, and out of its protected paths, work.
So does a workspace that you open through a link, and an absolute link that
uses another name for the workspace. On macOS, for example, `/var/folders`
and `/private/var/folders` are the same directory.

The refusal names the path that the agent asked for, and says when a link on
the way is the reason. It does not say where the link leads, so it does not
tell the agent about a file that is protected or
[hidden](#keep-the-agent-away-from-files). The `denial` in the session's record
of the call names the path that is off limits. If you want the agent to use the
file, make the link point straight at it or have the agent use its real path.
Some build tools keep a tree of links outside the workspace that lead back to
its source files. Name the source files themselves instead.

A path that goes on below a file, such as `.env/x`, cannot exist. When the
agent may not read that file, because it is protected or a deny rule covers it,
`read`, `view_image`, `list`, `glob` and `grep` answer as they do when the file
is not there, mostly that the path does not exist. The other tools can still
show that the file exists. A write to `.env/x`, for example, fails with
`Not a directory` if `.env` is a file.

When the agent asks to read a file that does not exist, the answer can suggest
files with a similar name. It leaves out a protected or
[hidden](#keep-the-agent-away-from-files) file, and one whose path a deny or
ask rule for reading covers.

This is a check by Verona's own tools, not a sandbox. It sees the links as
they are at that moment, and commands that the shell tool runs do not go
through it. [Confine the local shell](#confine-the-local-shell) for that.

## Keep the agent away from files

List the paths the agent must not touch in a `.veronaignore` file. It uses
`.gitignore` syntax and applies to its own directory and everything below
it, so you can put one at the workspace root or in any subdirectory. A
deeper file overrides a shallower one, and files in the directories above the
workspace apply too. The `visibility.ignore_files` setting
[names other files](configuration.md#ignore-files) instead, or more of them.

```gitignore
.env
secrets/
*.pem
```

The built-in file tools treat a matching path as off limits:

- `read`, `view_image`, `edit`, `multi_edit`, `write` and `apply_patch`
  refuse it with a `Permission denied` tool error, whether or not the file
  exists. A patch that names an excluded path changes none of its files.
- `glob`, `list` and `grep` leave excluded files out of their results, even
  with `include_ignored` or a `glob` filter that names them, and refuse to
  search an excluded directory.
- `lsp` refuses a query about an excluded file. It leaves locations in
  excluded files out of its results and withholds an edit proposal that would
  change one.
- Verona collects no diagnostics for an excluded file after an edit, and
  `lsp_diagnostics` refuses to report on one.
- Verona does not load an excluded
  [instruction file](configuration.md#which-instruction-files-a-session-may-load)
  of the project.

A listing ends with a notice when it left something out, so that the agent
does not take it for complete:

```text
[Left out 3 entries that a .veronaignore file excludes.]
```

The notice never names an entry. An excluded directory counts as one entry.
The count covers every excluded entry in the directories that the tool went
through, whether or not it matches what the agent searched for, so the agent
cannot use a search to guess a name. `lsp` gives no such notice.

The tools check the path as written, after resolving `.` and `..`. Then they
follow its symbolic links one at a time, as the operating system does, and
check every name the path has on the way: the full name that each link gives
the file, and the file it finally leads to. The path is refused if any of
these names is excluded. So a link to an excluded file is refused, and so is a
path through a link to an excluded directory. A chain of links that passes
through an excluded directory is refused too, even when it leads back out to a
file that is not excluded. If `.veronaignore` lists `vault/private/`, `vault`
is a link to `pub` and `a` is a link to `vault`, then `a/private/key` is
refused, and a listing of `a` or `vault` leaves `private` out. A listing still
shows a link that leads to an excluded file, under the link's own name.

Another spelling of an excluded path is refused as well. On a file system that
ignores letter case, as macOS uses by default, `SECRETS/key` is refused when
`secrets/` is excluded, whether or not the file exists.
[Ignore files](configuration.md#ignore-files) says when case matters. Where it
does not matter for `.veronaignore`, `glob`, `list` and `grep` also ignore the
case of the patterns in `.gitignore` and `.ignore`.

A path that goes through more than 40 links, such as a loop of links, is
refused because it cannot be checked. If a name up to that point is excluded,
Verona refuses the path as it refuses any other excluded one, and the error does
not mention the links. This also holds for a call that Verona refuses before it
asks for approval. The check happens before the tool opens the file, so it does
not see a link that changes in the meantime.

Verona refuses a call that names an excluded path before it asks for approval,
so nobody has to answer a question that changes nothing. The file tools and
`lsp` check the path again when they run, because a file can become excluded
while a call waits for an answer. A shell command that starts in an excluded
directory is not refused. It goes through the usual approval.

An ignore file that is there but cannot be read could hide anything in its
directory and below. So the tools refuse every path there, and the error names
the ignore file. This covers a file without read permission, a directory in its
place, a symbolic link that leads to no file, and a file with a line that is not
UTF-8 or not a valid pattern. The other lines of such a file do not count until
it is fixed:

```text
Permission denied: `src/main.rs` cannot be checked, because the ignore file `src/.veronaignore` cannot be read: line 2 is not a valid pattern. [...]
```

Fix or remove the file yourself. The agent's file tools cannot, because they
refuse the ignore file too. A call that does not need the file still works.
`glob`, `list` and `grep` fail only when they need it for the directory they
start in. When they come to one further down, they leave out everything in its
directory and end with a notice:

```text
[Left out everything in 1 directory, because its ignore file cannot be read. `src/.veronaignore`: it is a directory. Ask the user to fix or remove it.]
```

`lsp` leaves out locations in such a directory without a notice, as it does for
excluded files. A missing ignore file excludes nothing and is no error. If
Verona has no permission to look for one in a directory, it treats that
directory as if it had an unreadable one, and the error says so.

Nothing in a session lifts the refusal: no permission rule, permission mode
or approval, and no instruction in the conversation. To give the agent a
file back, change the rule in `.veronaignore`. For the agent, changing that
file is an ordinary write under the usual permission rules. List
`.veronaignore` in itself to keep the agent from changing it.

`.gitignore` and `.ignore` rules only keep files out of `glob`, `list` and
`grep` results. The agent can still read or edit such a file by name. If a tool
cannot open one of these files or Git's `info/exclude`, for example because of
its permissions, the result can hold files that its patterns would leave out. The
result then ends with a notice:

```text
[The patterns of `src/.gitignore` do not apply, because it cannot be read: permission denied.]
```

There is no notice about a file that the agent may not read, such as one that
`.veronaignore` excludes or one above the workspace. The same holds for a
symbolic link that leads out of the workspace or back to itself.

These tools never open an ignore file that is not a regular file or a link to
one, because a named pipe in its place would keep them waiting. This also holds
for `.gitignore`, `.ignore` and Git's `info/exclude`, except that one of these
counts as empty when it is a directory or a link to `/dev/null`. When a tool
comes to a file that it does not open, it leaves out everything in the directory
and ends with the notice shown above. When the file is in the directory it
starts in or above that, the call fails and names the file. With
`include_ignored`, `glob` and `list` do not need the files that hold only search
rules.

This is a guardrail against careless reads and edits by Verona's own tools,
not a sandbox. The shell tool and the commands it runs can still reach
excluded files, even [inside the sandbox](#confine-the-local-shell). So can a
language server, whose hover text can quote one. Keep secrets outside the
workspace when the agent must not reach them at all.

An embedding application passes one `PathVisibility` value to every tool,
through `with_visibility` or the tool's configuration, and to the scheduler,
in `SchedulerConfig::visibility`. One that takes file checkpoints also passes it
to `Checkpoints::new`, so that
[the notice after a rewind](workspace-references.md#using-a-session) names no
excluded file. File checkpoints have a list of ignore files of their own, which
also holds only `.veronaignore` by default and applies only at the workspace
root.
[What gets captured](../crates/verona-checkpoint/README.md#what-gets-captured)

## Changes to files you have read

During a local run, Verona watches files returned by `read` and `view_image`. If another program modifies, removes or recreates one, Verona records a file-change notice for the next model turn. The model must read the file again before writing over stale contents. The watcher checks current read permissions before inspecting a path and coalesces repeated notifications. Writes performed by the same session update its recorded view of the file. The notice names the file the way the file tools do: relative to the workspace root with `/` separators, `.` for the root itself, and by its absolute path when it is outside the workspace root.

## Inspect a recorded session

To inspect the live Git checkout, run `verona inspect git -C <directory>`. Add `--json` to read the branch, full commit ID, staged and unstaged counts by change type, untracked files and conflicted paths. Moves count as an addition and a deletion. This view also works before the checkout has any Verona sessions. The session's initial prompt includes the branch, commit and a compact change summary.

From the project that owns the session, use the context view to see the current sequence of entries and estimated token costs. The scopes view shows the attempt tree and recorded outcomes.

```sh
verona inspect context
verona inspect scopes
verona inspect scopes --json
```

The scopes view shows each attempt’s goal or brief, its narrative and the
available result projections. The context view shows the projection selected
for that revision. Both commands display plain scope text on a single line,
[escaping control characters](#text-that-could-control-your-terminal). Verona recognizes text from model scope tools
and after-edit checks even when another session already stored the same
bytes as plain text. Replaying a repair shows the original brief and passing
headline. Inspection also shows the check output in the narrative and result.
For older records without that evidence,
Verona uses the stored media type. Mixed content and unrecognized fields
stay visible in their stored form. Add `--json` to retain the original scope
strings, including serialized content items.

These views default to the most recently used session in the project, the one that `verona sessions list` shows first. If Verona cannot read one of the project's sessions, it cannot tell which is the newest. The command then names that session and stops. Supply `--session` to choose another session or `-C` to locate the project from another directory. The example commands assume `verona` is on your `PATH`. For a local build, use `./target/debug/verona`.

Inspect a specific model request by the invocation ID from the session. This reads the frozen input and its source map from the store. A later change to a file, prompt or model setting cannot change those bytes.

```sh
verona inspect invocation "$INVOCATION_ID" --json
verona inspect context --session "$SESSION_ID" --revision "$REVISION_ID"
```

To see both a rejected draft and an accepted revision, inspect decisions.
The report lists proposals and signals separately in ID order. Each row
gives the latest verdict or resolution at the selected position, who made
it and the policy used. The output includes references to stored objects
without reading their contents. External and unknown actors appear by
type only. Custom signal kinds appear as `other`.

```sh
verona inspect decisions --session "$SESSION_ID"
verona inspect decisions --session "$SESSION_ID" --through "$EVENT_SEQ" --json
```

The default position is the session head. `--through` includes the named
event, starting at 1. To see a proposal when it was made, use its
`defined_by.seq`. To see the decision, use `verdict.defined_by.seq`.
These positions can coincide. A null `verdict` means the proposal still
awaited a decision. A null `committed_by` means no transition had carried
it out at that point, even if the verdict was already `accept`. For signals, compare
`resolution` with `carried_out_by` in the same way. A carrying event's
`seq` identifies its row in `inspect transitions`.

To find the revisions around a scope change, list the committed transitions in journal order. Each row identifies the operation, epoch and attempts that opened or closed. The previous revision is the one the change replaced. The basis is the last **entry** the new path kept. A fold can keep an entry from much earlier in the session.

```sh
verona inspect transitions --session "$SESSION_ID"
verona inspect transitions --session "$SESSION_ID" --json
```

Find the operation of interest, such as `scope.finish`. Use `revision.previous_head` from its JSON row for `BEFORE_REVISION` and `revision.id` for `AFTER_REVISION` below. The first change can have no previous revision. The report links each decision to its proposal or signal and distinguishes the transition policy from the decision policy. A recorded cost estimates tokens billed again and identifies provider-bound entries dropped from replay. A missing cost appears as `null`, distinct from an estimate of zero. This view needs only the journal and does not read the content objects.

Compare two recorded context revisions in either order. The report lists entries removed from the first path and added to the second. It links folds and scope results to the changed entries they cover, and copied entries to their recorded sources. For a fold in the middle of a path, this shows which entries the result summarizes and which later entries were copied.

```sh
verona inspect diff revisions "$BEFORE_REVISION" "$AFTER_REVISION" --session "$SESSION_ID"
verona inspect diff invocations "$BEFORE_INVOCATION" "$AFTER_INVOCATION" --json
```

Invocation comparisons search all sessions in the project unless you supply `--session`. The report shows changed fields of each frozen input. It gives the first changed byte offset in the provider request, the bytes removed there, and the bytes to insert to reproduce the second request. Each byte span is a UTF-8 string when possible and otherwise an array of byte values. An identical request has a JSON `request` value of `null`.

The inspector reads an existing store using the same project identity and storage roots as the engine. To inspect a store created under a custom `VERONA_HOME`, use the same setting. [Configuration](configuration.md) · [Supported platforms](platforms.md)

Context inspection uses the model of the last request of the conversation that a model received in the displayed epoch. The summary of a fetched page and the handoff of a compaction do not count, because they can run on another model. For recognized OpenAI and versioned Claude models, `verona inspect context --json` names the tokenizer family and reports offline text estimates plus estimated message framing. Claude uses the pinned ctok reconstruction for its 3.x–4.6, 4.7 and 4.8-or-newer families. The estimator removes the provider’s fixed per-message frame from each text fragment. Newer Claude versions share the 4.8 approximation. Unmapped model names and sessions without an observed model use the heuristic.

Each entry's estimate counts what the entry adds to a request. A scope result counts as the message, tool result or replayed trace that the model receives, or as the line that reports the closure when no result was stored. A tool result includes the notice that marks its output as untrusted. Content that the last request of the conversation left out, such as the search results of another provider, counts as zero. If no request can carry the recorded entries, the view counts the stored content of each entry instead and gives the reason, in JSON as `preparation_error`.

### Preview a request from Rust

Use `SessionReader::preview` to see how an adapter would render the current
working context with a prospective model configuration. Get the reader
from `handle.reader()` or reopen the recorded session with
`SessionReader::open`.

```rust
let view = reader.preview(&model_config, &adapter)?;
let revision = view.head_revision_id;
let through = view.as_of_seq;
let sources = &view.lowered.source_map;
```

The revision, journal position and epoch preamble come from one snapshot.
A future turn may include queued input or a fresh scope status and use
a different revision. An empty context or incomplete
tool round can prevent rendering. The read uses fresh cache placement and
leaves hosted search delegation off. It does not run tools, check a live
budget, send a request or store a new invocation.

Treat the body and its source map as private session data.

This read and the other `SessionReader` reads in this guide block while they
use the store. In async code, pass the read to `SessionReader::offload`, which
runs it on a blocking thread. A debug build panics if a replay runs on an async
worker. `SessionReader::subscribe` is async and reads on blocking threads
itself.

```rust
let state = reader.offload(SessionReader::state).await?;
```

### Read an archived request from Rust

For a past invocation, use `verona inspect invocation` or pass the
invocation ID and a committed journal position to `SessionReader::invocation_at`.

```rust
let through = reader.head()?;
if let Some(frozen) = reader.invocation_at(id, through)? {
    let status = frozen.record.status;
    let received = frozen.record.model_received();
    let bytes = &frozen.request;
    let sources = frozen.source_map.as_ref();
}
```

The reader returns the original bytes without rendering or sending a
request. They can contain non-UTF-8 data. The source map is optional.
A prepared request alone gives no evidence of model receipt.

`frozen.as_of_seq` is the position you chose for inspecting dispatch
status and output references. `frozen.record.input.observed_through_seq`
is the position the engine observed when it built the input. To read a
recorded output, pass its reference to `reader.object`.

A valid position before preparation or an unknown ID gives `None`.
Invalid positions, missing request bytes and missing or unreadable
referenced maps return errors. Treat archived inputs as private session
data.

### Inspect history from Rust

Save the preview's journal position to see which scopes, controls and
invocations were in effect at that point. With the same `SessionReader`,
you can later compare that state with a newer one.

```rust
let then = reader.state_at(view.as_of_seq)?;
let end = reader.head()?;
let changes = reader.events(view.as_of_seq, end)?;
let transcript = reader.transcript(view.as_of_seq, end)?;
let now = reader.state_at(end)?;
```

The event list starts just after the preview and includes the event at
`end`. It contains the recorded envelopes, including internal facts and
unrecognized versions. Treat them as private session data. Use
`verona_model::id::Seq::ZERO` as the lower bound to start at the first
event.

The transcript uses the same bounds. It shows durable client events,
including earlier tool activity that has since left the context. Live
previews are excluded. A range containing only internal records returns
an empty transcript immediately, even with the writer still open.
When reading in pages, use the upper bound as the next cursor.

Equal bounds return an empty list. A state needs a committed
position starting at 1. Reversed ranges and positions beyond the current
head return errors. These reads do not restart work or change the session.

### Inspect recorded settings

To see the role and permissions in force at a particular point, use the
session ID and a committed event number from the session history.

```sh
verona inspect settings
verona inspect settings --session "$SESSION_ID" --through "$EVENT_SEQ" --json
```

Without a session ID, the command selects the most recently used session
in this project. `--through` includes the named event, starting at 1. Omit
it to read the current head. The report gives the position it used, so
you can repeat the same query after the session advances.

The report lists the selected role, explicit model overrides and effort,
the catalog reference when recorded, the effective tool permission mode,
and the four approval modes. To check which provider actually received
a request, use `verona inspect invocation` with its invocation ID.

The configuration layers appear in journal order, with the event that
applied each layer and the reference to its stored values. A refresh can
replace earlier ambient settings. The inspector reads the recorded state
without consulting current settings files. It omits the ambient values,
external source locations and unrecognized source data. Role and model
names are visible.
[Control characters](#text-that-could-control-your-terminal) show as escapes.

### Inspect recorded settings from Rust

Pass the same committed position to both reads to see which settings
applied and where they came from.

```rust
let at = view.as_of_seq;
let settings = reader.settings_at(at)?;
let state = reader.state_at(at)?;
let sources = state.config.applied().map(|layer| {
    (layer.applied_by, &layer.config.source)
});
let approval = &state.controls.approval;
```

`settings` includes the selected role, model overrides, effective
permission mode and recorded configuration. The layers in `sources`
appear in journal order. A refresh can replace earlier ambient values
while an explicit user choice remains in force. A child’s permission
mode is capped by its original parent task once that task is recorded.
The reader uses stored objects without opening a writer or consulting
today’s settings files. Before loop initialization, `settings.loop_config()`
reports that the starting configuration is missing.

### Retrieve archived work in a session

In a headless session, ask the model to find a note or outcome from earlier work. The model can call `archive_search` with a literal phrase such as `{"query":"migration plan"}`. Each hit includes a short excerpt and a handle. Passing the handle to `archive_load` brings the indexed text into the current conversation as a fresh tool result. The result entry and the next invocation record the source event. A closed scope stays closed.

Each load returns up to 8 KiB of UTF-8 text. Pass the page’s `next_offset` as `offset` with the same handle to continue. A handle names its record’s kind: `message_received`, `message_sent`, `content`, `note`, `outcome` or `export`. `archive_load` refuses a handle with any other kind, or one that names no record in this session, as invalid arguments. Both tools read only the current session in its assigned project. Engine clients can enable them with `EngineBuilder::with_archive_tools()` when building or reopening the engine. Existing sessions retain their frozen tool list.

### Inspect lifecycle decisions from Rust

A rejected proposal has no transition to follow. Start from a saved
journal position to find the proposals that existed then, including
those that had no verdict yet.

```rust
let state = reader.state_at(view.as_of_seq)?;
for record in state.context.proposals() {
    let requested_by = &record.proposal.proposed_by;
    let decided_by = record.verdict.as_ref().map(|v| &v.decided_by);
    let transition = record.committed_by;
}
for record in state.signals.iter() {
    let resolution = &record.resolution;
    let unwind = record.carried_out_by;
}
```

Each list is in ID order. Each record has the latest verdict or
resolution at that position. Use `reader.events(after, through)?` for
chronological changes, including earlier escalations. An automatic
acceptance can record a proposal and verdict inside the transition.

### Connect a JSON-RPC client

Run `verona serve` or `verona serve --stdio` as a subprocess for one client. Send one JSON-RPC frame per line on stdin and read replies and notifications on stdout. Use `-C DIR` to select the project. The following command negotiates protocol version 1 and then closes the input pipe.

```sh
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"version":1}}' | verona serve
```

Use `verona serve --socket "$XDG_RUNTIME_DIR/verona.sock"` on Unix for multiple same-user connections. Supply an existing parent directory. Each client initializes its own connection. A running turn continues when a socket client disconnects, and another client can subscribe, catch up, and answer a pending approval. Initialization and read-only replay work without provider credentials. The first request to open a writer loads the project's host configuration, registered commands, tools and configured provider credentials, and starts configured MCP servers. Opens that arrive while this runs wait for it and share its result. If it fails, they report the error, unless it is only about the session of another client, and the next open loads everything again, so you can fix the cause without restarting the server. Unless it can only resume sessions, as described next, a successful load is used until the server stops. Restart the server to reload it.

A resumed session continues on the model, settings and catalog that it recorded, so it opens even if no provider can serve the [role](roles.md) `main` with your current configuration. A new session needs `main`. If no provider can serve it, the error gives the reason for each provider, and the next new session loads everything again. If a session cannot be resumed because its provider has no key, the error says which key it needs, and the next attempt loads everything again. Sessions that are open already keep running when the server loads again. While `main` works, the server does not load again, and such a session opens. Its next turn then fails unless the client chooses another model for it. The turn's error gives the same reason as `verona run`, such as the environment variable that holds the missing key, but leaves out the path of a key file or helper. An open session does not find a key that you add later, so restart the server to use one. [Wire methods and frame examples](protocol.md)

Closing stdio, sending SIGTERM on Unix, or pressing Ctrl-C stops the server. It interrupts active turns, waits for their writers, and releases the socket. It kills a credential helper that is still running. A later server can replay or resume the sessions. Normal EOF and SIGTERM exit with code 0, Ctrl-C with code 130, and a transport or startup failure with code 1. If the server stops while a turn fails, the error goes to the session's clients and does not change the code. Only a session that cannot be read or written, or a crash of the turn, makes it 1.

### Use Verona from an ACP editor

Launch `verona serve --acp` over stdio. The editor sends its project directory on session creation or load. Verona uses the directory it started in, or the explicit `-C DIR`. Supply that flag when the editor starts processes outside the project.

A Zed custom agent entry for one checkout can look like this. Replace both example paths with the installed Verona binary and your checkout. [Zed external agent settings](https://zed.dev/docs/ai/external-agents#custom-agents)

```json
{
  "agent_servers": {
    "Verona": {
      "type": "custom",
      "command": "/path/to/verona",
      "args": ["serve", "--acp", "-C", "/path/to/project"]
    }
  }
}
```

The adapter accepts ACP v1 text, images and resource links. An image whose `mimeType` is not a valid media type, such as `png`, is rejected as invalid parameters. A `file` resource link is attached by its literal path, so a file named `notes#L12` (which a link spells `notes%23L12`) is attached whole rather than read as a line selection. An `#L` fragment on the link selects lines instead, as editors such as Zed write a selection: `file:///w/src/main.rs#L10:20`, `#L10-20` and `#L10-L20` attach lines 10 through 20, and `#L10` attaches line 10 alone. Lines count from 1, and the selection is attached like `--attach 'src/main.rs#L10-L20'`. A fragment that starts with `L` and a digit but is not such a range, such as `#L0` or `#L20:10`, fails the prompt rather than attaching the whole file. Any other fragment is ignored and the whole file is attached. Other resource links, such as HTTP(S) URLs, are read like an `--attach` value. An editor can approve or deny a requested operation once, cancel the active turn, or reopen a saved session by ID. The editor receives assistant text, tool activity and file diffs as session updates. Scope changes, context revision IDs and notices, such as a budget warning or [why login capture failed](configuration.md#find-out-why-login-capture-failed), appear as text. Created files have a native ACP diff when the journal retained their full contents in the patch. For edits the editor receives the recorded unified patch and file location. Replaying a session uses its recorded result even if the file has since changed.

When context pressure triggers compaction, the handoff stays in the recorded invocation history. The editor shows the conversation without the internal summary, both during the turn and when you reopen the session.

Verona uses its configured workspace, system instructions and provider credentials. An editor can add stdio MCP servers to a session with `mcpServers` on `session/new` and `session/load`. Leave the array empty to use just the configured tools. Each client server runs a program in the project directory, so review the editor's server settings and approve that checkout with `verona trust -C /path/to/project --yes` first.

For example, an editor can send this `mcpServers` value to make a notes server's `search` tool available as `mcp__notes__search`.

```json
[{"name":"notes","command":"/path/to/notes-server","args":["--stdio"],"env":[]}]
```

Use an absolute executable path, separate arguments and an array of environment entries with `name` and `value` fields. Verona strips host provider credential variables, including configured aliases. Server names must be unique and must not conflict with configured servers. An entry under `mcp.servers` that has only flags or filters counts as one, because the editor's server would run without them. The normal tool permission rules apply. HTTP and SSE transports are unavailable over ACP.

The server runs only for the session that requested it. Verona saves the tool definitions in the session's fixed preamble and keeps launch arguments and environment values out of the journal. On a fresh connection, supply the servers again with the same tool definitions to resume the session. Start a new session to change the tool set.

### Steer one turn from Rust

Get a handle with `AgentLoop::steering()` before starting `run()`. A
successful `send` returns the ID of a recorded message. It may reach the
model in a later invocation. A successful `interrupt` acknowledges the
recorded request. Await the run to know when cleanup has finished.

A handle belongs to one run. If the writer finishes while a request is
in flight, the caller receives the writer’s recorded result or
`SteeringError::RunEnded` if the writer never took the request. Get a
fresh handle for the next run. Earlier handles never forward work to it.

### Manage and transfer sessions from Rust

An open `verona_store::layout::ProjectStore` can rename an idle session with `rename_session(id, expected_head, title)` or archive it with `archive_session(id, expected_head)`. Use the current journal head for `expected_head`. If another writer owns the session or the head has advanced, reload before retrying. Archiving seals the journal. Its history remains available to inspect and export.

`export_session(id, writer)` writes a versioned JSON-lines bundle containing the journal through one consistent head and its referenced immutable objects, including frozen settings and attachments. Write to a temporary file and publish it after the call succeeds. Bundles include conversation content and tool results. A linked parent or child has its own journal and can be exported separately.

`import_session(reader)` verifies the bundle and restores its original session ID and recorded project assignment in the destination store. Import before opening the session for writing. Importing the same history twice succeeds. A conflicting existing history returns an error. Restore a session into storage for its recorded project if you intend to resume it there.

### Search archived work from Rust

With an open `verona_store::layout::ProjectStore`, call `store.search(&ArchiveQuery::new("migration plan"))` to search a literal phrase across that project's sessions. Import `ArchiveQuery` from `verona_store::search`. Set its `session`, `project`, or `scope` field to narrow the search. A scope search includes descendant attempts and work covered by a retroactive fold, even after an attempt has closed.

The default limit is 50 hits, newest first. Each hit has a snippet and the event reference for the original message, context entry, note, outcome, or export. If a restore is still copying referenced objects, the result's `incomplete_events` count tells you how many events may have missing text. Run the same query after the objects arrive to pick them up.

Search indexes text and JSON objects whatever the case of their media type, so a note typed `Text/Markdown` is found. When an upgrade changes what the index holds, Verona rebuilds a session's index from its journal the next time the session is searched or written.

## Understand startup warnings

If Verona skips a child profile, the warning identifies its source
(`Native` or `Claude`), the field and a failure category. The failure
`Misspelled` means that a Claude profile has an unrecognized field that
could be a misspelled limit, such as `tools` or `maxTurns`. The warning's
field, such as `Tools` or `MaxTurns`, says which limit is closest. Verona
skips the profile, because its child could otherwise do more than the
author intended. Correct a misspelled `tools` or `disallowedTools`. Remove
any other, because Verona cannot apply it and also skips a profile that
spells it correctly.
[Fields that could be a limit](../crates/verona-commands/README.md#claude-code-compatibility)

A partial Claude import can report a skipped tool or a field that Verona
does not use. The log names a field that Claude Code documents, such as
`Color`. It shows any other as `Unrecognized` and hides the name, as it
hides the spelling of a misspelled field, because it could be any text.

The log hides the path of the profile too. Run `verona doctor` with the same
`-C` and `-c` options to see it. A `layouts.agent` check gives the path of
each file that Verona skips or imports in part, with the field or the line
and the reason. The failure `NotSearched` stands for a directory of agents
that is a link or is past a limit of
[the search](#delegate-to-a-child-session). The check never prints the value
of a field:

```text
[warning] layouts.agent: /work/.claude/agents/review.md (skipped: unrecognized field maxTurn could be a misspelled maxTurns)
[warning] layouts.agent: /work/.claude/agents/tests.md (imported in part: Verona does not use the field color)
```

One more line has no startup warning, because one file can replace another on
purpose. It names a file that loads but is not used, and the file that is used
instead:

```text
[ok] layouts.agent: /home/me/.claude/agents/review.md (not used: /work/.claude/agents/review.md has the same name)
```

A session reads these files before you
[trust the checkout](configuration.md#workspace-trust), so the checks cover
them in an untrusted checkout too.

Rejected values and parser messages stay out of the log. A Git warning
identifies the failed step, such as `head` or `status`. The model sees
that Git information is unavailable. A directory outside a Git repository
produces no warning.

Automatic discovery reports skipped skills and counts command problems.
Use `verona commands list` for the detailed command report. `verona doctor`
does not check command files. The command report names a
field in a Claude command file that could be a misspelled limit. A command's
answer stays separate from the log. The usual log level, `--quiet` and
`--log-file` also apply to these warnings. Only an eligible development
terminal can reveal a private path, as described below.

Verona also logs these settings, which it loads but does not use:

- a top-level configuration key that no section claims, including one from
  a `VERONA_*` variable or a `-c` option
- an unknown key in `[checks]`, `[prompt_cache]`, `[mcp]` or `[decision]`
  ([Unknown keys](configuration.md#unknown-keys) lists the sections where one
  is an error)
- a `VERONA_*` variable whose name is not a valid key
- a [host-only section](configuration.md#host-only-sections) in the project
  or checkout-local file

`verona run` and `verona sessions resume` log these before the session
starts. `verona serve` loads its configuration when a client first opens a
session, so it logs them then. If that open fails, a later one repeats none
of them. The log names the layer, such as `project` or `env`, and the
host-only section. It hides an unknown key or variable name. Run
`verona config validate` with the same `-C` and `-c` options to see each
name and where it is set. Use it too when startup fails, because a failure
before logging starts leaves these warnings out.

When you resume a session, Verona logs a warning if the working directory
that the session recorded is not an absolute path on your system, for example
because the session comes from another operating system. The session still
runs, in the directory that you resume it in. The log leaves the path out, and
`verona sessions show` prints it.

Verona also logs each instruction file that a new session skips or cuts:

- an `AGENTS.md`, `AGENTS.override.md` or `CLAUDE.md` file that Verona cannot
  read
- a file or import of the project that
  [the `read` tool could not read without asking you](configuration.md#which-instruction-files-a-session-may-load),
  such as a symbolic link to a file outside the project
- an [`@` import](configuration.md#instruction-files-and-imports) that is
  missing, cyclic, too deep, too large or outside the allowed directories, or
  that starts with `~` when Verona has no home directory
- an entry of `external_imports` that
  [allows nothing](configuration.md#which-instruction-files-a-session-may-load),
  for example because the file does not exist
- a file that the 32 KiB cap on instructions cuts short or leaves out

`verona run` logs these before the session starts. `verona serve` loads the
files when a client first starts or resumes a session, so it logs them then.

A session records its instructions when it starts, and uses that record when
it is resumed. `verona sessions resume` still loads the files for the
[child sessions](#delegate-to-a-child-session) that the session may start, so
it logs these too. To use a file you have fixed, start a new session. With
`verona serve`, restart the server first, because it keeps the files it
loaded until it stops.

The log gives the scope, `user` or `project`, and for a cut file its size and
the bytes kept. It hides the path and the reason. Run `verona doctor` with
the same `-C` and `-c` options to see both. For a file outside the project, it
also says that you can allow it with `external_imports`. For a file that an
[ignore file](#keep-the-agent-away-from-files) hides, it names the ignore file
to change. An `@name` in the plain text of `CLAUDE.md` counts as an import.
Write it in backticks if it is not one.

A session can load
[more instruction files](configuration.md#instruction-files-in-other-directories)
while it runs. Verona then logs one warning for each directory where it skips
or cuts some, with the number of each. The session records which files they
are and why, in the `snapshot.recorded` event whose source is `instructions:`
and the directory.

`serve --stdio` reserves standard output for protocol frames. Unix socket
disconnects can produce warnings before the first session starts. The
listener keeps accepting clients while a log destination is slow. If
the warning queue fills, it drops further disconnect reports.

## Read local session traces

For a line of JSON on each completed invocation and operation, enable
info logging and choose a log file. The CLI defaults to warnings.

```sh
verona run --log-level info --log-format json --log-file trace.jsonl "Review the README."
```

Filter for `target` equal to `verona_telemetry::span` and message `finished`.
The `spans` array starts with the session and includes any enclosing
attempts. The current `span` ends with an `outcome` of `ok`, `error` or
`cancelled`.

| Span name | Fields |
| --- | --- |
| `session` | `session_id` |
| `attempt` | `attempt_id`, `scope_id` |
| `invocation` | `invocation_id`, `provider`, `model`, `outcome`, `input_tokens`, `output_tokens` |
| `operation` | `operation_id`, `kind`, `operation_name`, `outcome` |

Token counts are numbers. Input includes cache reads and writes. An
unreported count is absent, and a reported zero stays zero.

Local logs now use only [reviewed provider and model pairs](../crates/verona-log/README.md#reviewed-metadata).
An unknown provider hides both names. A reviewed provider can appear
with `model` set to `unknown`. Registered tools keep `kind` set to `tool`.
Only an exact [reviewed tool spelling](../crates/verona-telemetry/src/span.rs)
such as `read` or `scope_finish` appears in `operation_name`. Other names,
including configured MCP names and aliases, now appear as `unknown`.
An unregistered operation has `kind` set to `other` and name `unknown`.

The same metadata appears in text logs. These events exclude prompts,
model responses, arguments, results and raw errors. Resuming a session
logs new work only. Local logs work without a collector.

In a JSON log, each event is one whole line, also the last one of a command
that has ended. In a text log, an event can have line breaks of its own if
its message comes from a library. Before `verona` exits, it finishes the
event that it is writing, in both formats, and starts no other. An event
that comes later is left out. A program that reads a log should still expect
a cut line, because three things can leave one:

- The process was killed before it could finish the line, for example with
  `kill -9` or by a crash. For every command but `verona serve`, that is
  also what `SIGTERM` does.
- The destination took more than a second for the last line, such as a pipe
  that nobody reads. Verona then exits without waiting longer.
- The disk was full.

Session, attempt, scope, invocation and operation IDs keep their full
spelling. Anyone with the logs can link these IDs across restarts, match
them to exported traces and sometimes infer creation times. Treat logs
accordingly. A `tag:` value used for correlation instead lets observers
match occurrences within one process, including across its sessions. A
new process generates a fresh key.

The CLI's built-in scrubber replaces known credentials with `[REDACTED]`.
It checks text logs as a whole and JSON strings after decoding escapes,
including strings in the current span and its parents. It also checks
for the complete spelling produced when the logging facade escapes
controls or quotes a nested string, even if the human formatter quotes
that text again. A short credential can mask unrelated text. In JSON,
field names, numbers, booleans and the formatter's timestamp and level
keep their original meaning. Exact matching cannot reliably find other
transformations or a truncated credential.

At debug level, the shell start event includes the operation ID and
`timeout_ns` in nanoseconds. It omits the command and its description
even with private logging enabled. Pipe errors identify the stream,
the I/O error kind and the operating system error code when available.

Library hosts can set `LogConfig::redactor`. The default configuration
has no redaction hook. A custom hook sees each formatted event before
the sink writes it. If the hook returns malformed JSON or
several lines, the JSON sink writes a single event with `[REDACTED]` as
its message and omits the original details.

Library hosts can install a scoped tracing subscriber while they await
`Engine::open`, for example with `tracing::instrument::WithSubscriber`.
Committed session events keep the subscriber from opening, even when
a different thread submits work. A scope around `SessionHandle::submit`
follows that command onto worker threads for its own diagnostics. It
leaves the destination of committed session events unchanged.

Use `verona_telemetry::init::LogConfig::build` or `build_with_writer`
for each scope. Verona's own diagnostics exclude prompts, model
responses and tool input and output at every log level. All its log sinks
drop events on targets beginning with `verona::content`, even when a
directive enables tracing inside a span. They also drop all diagnostics
from the `notify` file watcher (`notify` and `notify::` targets), since
these can include paths from tool arguments. File watching still works.
Private logging leaves both restrictions in place. Library callers can
use `ContentSummary::new` for byte and line counts. With no local sinks,
a session can still export its metadata to an OTLP collector.

Dependencies can log arbitrary text outside Verona's
[checked calls](logging.md). Limit their targets and treat verbose
logs as private. If you build your own subscriber, enforce your own
content policy.
`LogConfig::env_filter` alone lets a span directive enable events on other
targets. When mixing custom subscribers with Verona's, construct all
dispatchers before any thread begins tracing.
During concurrent setup, `tracing` can cache a custom subscriber's
unconditional decision for a new callsite across scopes.

### Private values in development

Log levels only control how many events you see. Checked private fields
stay hidden by default, including at `trace`. To inspect them during a
local `verona run` or `verona sessions resume`, use a development build
with debug assertions and the nondefault `dev-disclosure` feature. Set `VERONA_LOG_PRIVATE=1`
for that command only, with stderr attached to a terminal you control.

```sh
VERONA_LOG_PRIVATE=1 cargo run -p verona-cli --features dev-disclosure -- run --log-level debug "Review the README."
```

Only the exact value `1` works. File logging, redirected stderr and
`serve` keep strict privacy. Installing a tracing subscriber before CLI
setup, even temporarily on another thread, also keeps privacy strict.
A single warning appears on stderr before
any disclosure, even with `-q`. Configuration, later environment changes
and the OTLP endpoint cannot enable disclosure. Verona removes the
switch from child environments. Sensitive fields stay hidden. This
setting gives no extra access to raw content or exported attributes.

A terminal can be recorded. Every observer in the process can receive
the same private values before the final line scrubber. Use this mode
only when you trust all of them.

### Logging from a library host

For strict process-local correlation with scoped subscribers, call
`verona_log::install_strict()` once before creating workers. Early events
use a strict fallback and have no correlation key. If key generation
fails, identifiers are masked and `verona_log::take_correlation_warning`
returns a fixed diagnostic once. Tags can link activity across sessions
in the same process.

For strict privacy and a global subscriber in one call, use
`verona_telemetry::init::init_strict`. The existing `init` installs
only the global subscriber. Building a scoped dispatcher leaves process
privacy unchanged. A second privacy installation fails. If subscriber
setup or the warning fails, the process stays strict.

If threads can still log while your process exits, call
`verona_telemetry::init::finish` as its last step. It finishes the line in
progress and ends the log that `init` or `init_strict` set up. The log
cannot start again. Scoped dispatchers are not affected.

## Export session traces

To connect a live session to your OpenTelemetry collector, pass its full
OTLP/HTTP protobuf traces URL. Use a trusted endpoint and HTTPS outside
your local environment.

```sh
verona run --otel-traces-endpoint http://127.0.0.1:4318/v1/traces "Review this change."
```

Export is off by default. Environment variables alone do not enable it.
The URL must have an explicit host and omit credentials, query and fragment.
Verona checks the URL when it parses the command line and exits with
status 2 if the URL is
invalid. The error names the flag and the rule but not the URL. The
OpenTelemetry SDK supports collector headers through
`OTEL_EXPORTER_OTLP_TRACES_HEADERS`.

Use the collector's final address. Verona follows no redirect from it,
because the next host could get the headers, which often hold a key, and
the trace data. A URL that redirects, for example from `http://` to
`https://`, fails every export.

When an export fails, or the collector rejects some of its spans, Verona
logs the warning `traces are not reaching the OpenTelemetry collector`. Its
`failure` field gives the reason:

| `failure` | Meaning |
| --- | --- |
| `connection refused` | Nothing listens at the address. |
| `unreadable proxy variable` | Verona did not connect, because it [cannot read a proxy variable](configuration.md#proxies). `verona doctor` names it. |
| `could not connect` | No connection for another reason, such as an unknown host or a certificate that is not trusted. |
| `timed out` | The collector did not answer within two seconds. |
| `HTTP status 401`, or another number | The collector answered with this status. A 401 or 403 often means a wrong key, and a 3xx is a redirect. |
| `spans rejected` | The collector took the export but rejected some of its spans. The collector's own log may say why. |
| `request failed` | Any other failure, such as a connection that closed early. |

If `HTTP_PROXY`, `HTTPS_PROXY` or another [proxy setting](configuration.md#proxies) applies to the
collector, the failure can be the proxy's. For example, `connection refused`
can mean that the proxy is down, and `HTTP status 502` that the proxy cannot
reach the collector.

`failed_exports` counts the failed exports since Verona started exporting.
The spans in a failed export are lost. An export that a retry saves is not
a failed one. `rejected_spans` counts the spans that the collector rejected
in the exports that it took, also since Verona started exporting. The warning
leaves out the URL, the headers and the text of the collector's answer.

The warning comes back at most once every ten minutes while exports fail or
spans are rejected. If all the spans of an export arrive after a warning,
Verona logs `traces are reaching the OpenTelemetry collector again` at the
`info` level, which the CLI shows only with `-v` or `--log-level info`. The
outage can return within those ten minutes without a new warning. These
messages go only to the [local log](#read-local-session-traces), never to
the collector.
A failed export does not fail the run or change its output on stdout.

If spans end faster than they can be sent, the SDK's queue can fill up, and
the SDK then drops new spans. Verona does not report this.

The flag also applies to a session writer started by `sessions resume` or
`serve`. Offline inspection never exports. Restarting a writer begins a
new trace for the same conversation ID. Already recorded calls stay in
the journal and are never sent a second time.

The [GenAI spans](https://github.com/open-telemetry/semantic-conventions-genai/tree/main/docs/gen-ai)
retain session, attempt, scope, invocation and operation IDs. Anyone with
access can link these stable IDs to the journal and local logs. Spans also
report timing, outcomes and token counts. Input includes cache reads and
writes. A reported zero stays zero. Missing counts and counts too large
for a signed 64-bit integer are omitted.

Span names and attributes use the same reviewed labels as local traces.
For example, an Anthropic invocation can appear as `chat claude-opus-5-5`
and a registered built-in read as `execute_tool read`. An unknown provider
hides both provider and model. A known provider with an unrecognized
model gives `chat unknown`. Registering a tool alone no longer exposes its
name. Configured MCP tools and aliases appear as `execute_tool unknown`.

Export uses a separate, fixed list of fields. Local events, correlation
tags and private development values stay local. Prompts, model replies,
tool arguments and results, raw errors and credentials stay out of spans.
MCP tool calls and resource requests carry the operation's W3C
`traceparent` in `params._meta`. No process baggage is forwarded.

Export is best effort. The SDK batches work on a separate thread. A
collector outage does not roll back a committed session event. Embedders
can supply a provider with `EngineBuilder::telemetry` and
`verona_telemetry::export::Exporter::new`. Verona does not log the failed
exports of that provider.

## Text that could control your terminal

A checkout, a provider or a recorded session can hold characters that
control a terminal or change the direction of the text around them. Verona
shows such a character as an escape, for example `\u001B`. In a name or
another text that belongs on one line, a line break shows as `\n`. JSON
output uses the same escapes, and a JSON parser reads back the original
values.

Two outputs can go to another program that needs the exact bytes: the
reply that `verona run` or `verona sessions resume` prints as text, and the
request in `verona inspect invocation`. Verona escapes them only when
standard output is a terminal, and their line breaks and tabs stay.

## Report recorded token usage

For a recorded model call, `verona inspect invocation ID --json` includes `input_reconciliation` when the provider reported input usage. It shows the local baseline, the prediction calibrated from the preceding comparable dispatch, total reported input (including cache reads and writes), and their absolute difference. The report flags differences greater than 16 tokens and 5% of the reported input. A new model, tokenizer, adapter version or preamble starts from its own baseline.

Run `verona usage` for the current project. Use `-C DIR` to select another project, `--session ID` for one session in that project, or `--all` to aggregate every project in this Verona data directory. Add `--json` to read exact recorded token counts and estimated USD costs programmatically.

```sh
verona usage --all --json
verona usage -C ./example --session ses_00000000000070008000000000000000
```

The report groups invocations by project, session, role, provider and responding model. Input excludes cache reads and writes. Output includes reasoning. The report uses each session’s frozen catalog prices (those of [the catalog in use](roles.md#which-catalog-is-in-use) for older sessions without a recorded version) and includes completed and partial responses with recorded usage. A group with missing usage or pricing keeps its recorded token counts and reports an unknown cost (`null` in JSON). An empty report has zero invocations and zero cost. Reading usage works offline and does not require provider credentials.


## Session task list

The `update_plan` tool records an ordered task list for the session. The client receives each task's text and status along with a plain-text checklist. A call with an `items` array replaces the list, including completed tasks that should remain visible. An empty array clears it. A call with `{}` returns the latest committed list.

The list survives a context rewind and reopening the session. Verona restores the latest successful edit from the redacted task list saved with its result. This works even if another operation first stored the same bytes as plain text. Reads, failed or denied edits, and older results without a saved list leave the previous list available. If the latest saved list is corrupt, Verona reports the error when you read it or submit it for approval.

### Approve a plan before edits

Start a new session through `verona serve --stdio -c permissions.default_mode=plan` to work in read-only plan mode. The model saves the task list with `update_plan` and calls `submit_plan` with `{}` as its last call in a turn. Your client shows the saved tasks and the requested permission change in a [pending approval](protocol.md). Decline with feedback to keep planning.

Accepting switches this session to `accept-edits`. Future workspace edits can run without another prompt, subject to permission rules, protected paths and any parent session limit. The change survives reopening the session. Review the whole list before accepting. The tasks describe the proposal and do not constrain later edits to the listed files.

Each submission requires an explicit answer. An allow rule, a previous answer, a timeout or a headless fallback cannot approve it. If you interrupt the turn or change a control during review, request a fresh submission.

### Answer a structured question

A model can call `ask_user` with two to four numbered choices. A headless run uses option 1 by default. To select another option for a new session, run `verona run -c ask_user.default_option=2 "Help me choose a test strategy"`. Native wire clients can negotiate structured questions and send a selection or an allowed written reply. [Question protocol](protocol.md#structured-questions) · [Default and timeout settings](configuration.md#structured-question-defaults)
