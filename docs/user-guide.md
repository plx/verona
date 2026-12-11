# Using Verona

Build the CLI from the repository root and check its command-line options.

```sh
cargo build --locked -p verona-cli
./target/debug/verona --help
```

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
