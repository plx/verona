# Using Verona

Build the CLI from the repository root and check its command-line options.

```sh
cargo build --locked -p verona-cli
./target/debug/verona --help
```

## Work inside a scope

Engine clients can call `LoopSetup::with_scope_tools` before creating a session to advertise scope operations to the model. Pass a setup with the same tools when reopening the session. Tool permission rules and the session's lifecycle approval mode both apply. Under manual approval the client must answer the lifecycle request.

Call `scope_enter` with a goal that includes its success criteria. An optional brief appears with the short attempt handle, and an optional JSON Schema specifies the structured outcome. Ordinary work then accumulates under that attempt. Call `scope_finish` with the narrative or structured result the parent needs. If the result fails the contract, the tool explains the mismatch and the attempt stays open. On success, the selected result replaces the attempt's region in subsequent model requests. Earlier requests and the full attempt remain available in the inspector.

Use the other scope tools when the next step changes the direction of the work.

| Tool | When to call it |
| --- | --- |
| `scope_raise` | Report a finding beyond the current goal. The resolver chooses the nearest ancestor with a matching signal hint, then the parent. You can suggest a receiver by its opening handle. A signal from the root attempt goes to the user. |
| `scope_retry` | Make another attempt at the same goal, optionally carrying lessons. Retry the top attempt from its opening, replace a closed attempt's result, or start a fresh try at the head. |
| `scope_rewind` | Call with no cut to request the offered positions. Call again with a returned handle and any lessons to keep. |
| `scope_fold` | Request the offered positions, then give a cut, the retroactive goal and an optional outcome. To show a trace, select tool call IDs from the covered work and note IDs for stated facts. |
| `scope_note` | Save a finding with optional metadata. Its ID remains available after a fold or unwind. |
| `scope_export` | Register an artifact by kind and describe its contents, dependencies, and lifetime. The closing outcome links the attempt's own exports. |

Cut handles belong to the requesting operation. The engine checks the selected position against the current context before applying it. The available positions can include scope resume points, named checkpoints, the current user request and the position before a corrected tool call.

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
