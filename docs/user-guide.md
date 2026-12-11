# Using Verona

Build the CLI from the repository root and check its command-line options.

```sh
cargo build --locked -p verona-cli
./target/debug/verona --help
```

## Run a prompt

Set `ANTHROPIC_API_KEY` in the environment or configure an Anthropic credential source in your user settings. Run Verona inside the project, or select its working directory with `-C`. The command loads the applicable `AGENTS.md` and `CLAUDE.md` files and registers tools for the filesystem, shell, and nested task scopes. Its headless approver denies calls that require a person's approval.

```sh
verona run "Summarize the test suite."
printf '%s\n' 'Explain how this workspace is organized.' | verona run - --output-format json
verona run -C ./example --permission-mode plan --output-format stream-json "Review the last change."
```

The default text output prints the final model reply. JSON output includes the session ID, status, final text and any turn error. Stream JSON writes one client event per line as it arrives, including live output deltas. Use the session ID to inspect the recorded run. Logs and diagnostics go to standard error.

Choose another configured role with `--role`, override its Anthropic model with `--model`, or pass a configuration override such as `-c providers.anthropic.roles.main.effort=low`. The CLI reads credential helpers from host-controlled settings. A project's own permission settings can restrict a headless run. Use your user or personal settings, or an explicit command-line option, to grant additional access.

A completed turn exits with code 0. A setup error, model failure or iteration limit exits with code 1. Invalid command-line arguments exit with code 2. Press Ctrl-C to interrupt an active turn and wait for cleanup before the command exits with code 130. A turn that already finished retains its result.

## Work inside a scope

Engine clients can call `LoopSetup::with_scope_tools` before creating a session to advertise scope operations to the model. Pass a setup with the same tools when reopening the session. Tool permission rules and the session's lifecycle approval mode both apply. Under manual approval the client must answer the lifecycle request.

Call `scope_enter` with a goal that includes its success criteria. An optional brief appears with the short attempt handle, and an optional JSON Schema specifies the structured outcome. Ordinary work then accumulates under that attempt. Call `scope_finish` with the narrative or structured result the parent needs. If the result fails the contract, the tool explains the mismatch and the attempt stays open. On success, the selected result replaces the attempt's region in subsequent model requests. Earlier requests and the full attempt remain available in the inspector.

When a scope result selects a trace, subsequent requests show its archived calls and observations in their original order. The trace also shows any stated facts and how many entries and failed operations were elided. The source map links native items to their original entries. Copied provider-bound reasoning is omitted. A trace that would split a tool round or repeat an earlier call ID uses its cached rendering when one exists. A later call leaves earlier trace placements intact.

## Inspect a recorded session

From the project that owns the session, use the context view to see the current sequence of entries and estimated token costs. The scopes view shows the attempt tree and recorded outcomes.

```sh
verona inspect context
verona inspect scopes --json
```

These views default to the most recently used session in the project. Supply `--session` to choose another session or `-C` to locate the project from another directory. The example commands assume `verona` is on your `PATH`. For a local build, use `./target/debug/verona`.

Inspect a specific model request by the invocation ID from the session. This reads the frozen input and its source map from the store. A later change to a file, prompt or model setting cannot change those bytes.

```sh
verona inspect invocation "$INVOCATION_ID" --json
verona inspect context --session "$SESSION_ID" --revision "$REVISION_ID"
```

The inspector reads an existing store using the same project identity and storage roots as the engine. To inspect a store created under a custom `VERONA_HOME`, use the same setting. [Configuration](configuration.md) · [Supported platforms](platforms.md)
