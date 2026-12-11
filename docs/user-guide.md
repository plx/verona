# Using Verona

Build the CLI from the repository root and check its command-line options.

```sh
cargo build --locked -p verona-cli
./target/debug/verona --help
```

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
