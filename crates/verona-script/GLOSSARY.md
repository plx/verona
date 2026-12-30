# Glossary: verona-script

Shared terms, including [tool names](../../GLOSSARY.md#tool-names), and the
Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Runtime**: a script backend, the `Runtime` trait
  (`crates/verona-script/src/lib.rs`): `MontyRuntime`, which runs a separate
  Monty worker process (feature `monty`), or the test `MemoryRuntime`
  (`crates/verona-script/src/fixture.rs`). See
  [runtime](../../GLOSSARY.md#other-words-with-more-than-one-meaning) for
  the other meanings.
- **Step and suspension**: `Runtime::start` returns a `Step`: `Complete`
  with the script's value, or `Suspended` with a `Suspension` that owns the
  live interpreter. `Suspension::resume` consumes it, so each pending call
  is answered once.
- **Host call and reply**: a `HostCall` is a tool call the script asks the
  host to make, by qualified tool name and JSON arguments. The engine looks
  the tool up, authorizes, journals and runs it. A `HostReply` is the value
  or error the script then sees.
- **Batch**: `Batch` (`crates/verona-script/src/tools.rs`), the calls a
  script yields together, such as from `asyncio.gather`. It reaches the
  engine through the channel that `connect` puts in the call's environment
  handle; replies return in the same order.
- **Limits and resource**: `Limits` caps memory in bytes, execution time
  (time suspended in the host does not count), recursion depth and total
  host calls. `Limits::limited_by` applies a caller's ceiling. `Resource`
  names the limit that stopped a script.
- **Script snapshot**: `Snapshot`, a paused interpreter as bytes, tagged
  with its runtime, such as `monty`, and its version, so `Runtime::restore`
  can refuse a mismatch. Monty authenticates the bytes with a keyed BLAKE3
  MAC, which does not hide them. The host supplies a `SnapshotKey`.
  Runtime clones share the key and zero its storage on the last drop.
- **Stubs**: `ToolStubs` (`crates/verona-script/src/stubs.rs`), typed Python
  declarations for a selection of registered tools, browsed by `Query` through
  `script_tools`. A tool has three names here: the qualified name
  (`Stub.tool`, `HostCall.name`), the local name it is listed under, and the
  Python function (`Stub.function`: `tool_<name>`, or `toolx_…` when the name
  has a `-`). The qualified name is a `ToolName`. `checked_name` maps
  the Python function back to that name before dispatch.
- **Stub fingerprint**: `ToolStubs::fingerprint` returns a `StubFingerprint`.
  It covers the JSON tuples of origin, local name, full tool definition and
  declaration in registry order. The epoch records its 64 lowercase hex
  digits to detect drift on reopen.
- **Script tools**: `BuiltinTool::RunScript` runs a script and
  `BuiltinTool::ScriptTools` looks up the declared functions.
