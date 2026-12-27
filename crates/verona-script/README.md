# Running scripts in a host application

`verona_script::monty::MontyRuntime` runs a Python subset using the [Monty worker](https://pypi.org/project/pydantic-monty-runtime/1.7.0/). Verona builds with Rust 1.98 or later. Only applications that execute scripts need to provide a worker. The runtime starts a subprocess with a cleared environment, no filesystem mounts and no access to Verona's tool registry.

## Set up a worker

On macOS or glibc Linux, x86-64 or arm64, create a host-owned environment outside any project. From the Verona repository root, install the same pinned wheel used for conformance.

```sh
python3 -m venv "$HOME/.local/share/verona-monty"
"$HOME/.local/share/verona-monty/bin/python" -m pip install \
  --only-binary=:all: --no-deps --require-hashes \
  -r crates/verona-script/tests/worker/requirements.txt
"$HOME/.local/share/verona-monty/bin/monty" --version
```

Pass the trusted absolute path to `MontyRuntime::new` along with a private
random 32-byte snapshot key. Give `SnapshotKey::new` an owned `Box<[u8; 32]>`
dedicated to snapshots. Cloning a runtime shares the key. Dropping the last
handle zeroes its storage. The host supplies the same key after a restart.
The constructor checks for worker version 1.7.0 and fails if the worker
does not report it within 10 seconds.

## Enable scripts in an agent loop

Ordinary tool calls remain the default. The CLI and the engine's normal
dependency graph omit the interpreter. A Rust host using Monty depends on
`verona-script` with its default `monty` feature. Within this workspace,
request `features = ["monty"]` explicitly because workspace dependencies
disable defaults for this crate.

Select the ordinary tools and build the epoch preamble first. Then enable
scripts before calling `AgentLoop::start`. The example limits apply to one
execution.

```rust
use std::time::Duration;
use verona_script::{Limits, monty::{MontyRuntime, SnapshotKey}};

let runtime = MontyRuntime::new(worker_path, SnapshotKey::new(snapshot_key))?;
let setup = setup.with_scripts(runtime, Limits {
    memory_bytes: 32 * 1024 * 1024,
    execution_time: Duration::from_secs(5),
    recursion_depth: 64,
    host_calls: 10,
})?;
let agent = verona_core::r#loop::AgentLoop::start(session, setup)?;
```

The setup adds two tools. Use `script_tools` with `{"kind":"origins"}`,
then `{"kind":"names","origin":{"kind":"builtin"}}`. Ask for a declaration
with `{"kind":"tool","origin":{"kind":"builtin"},"name":"read"}`.
Descriptions are untrusted. Use the returned function names in the
`source` string passed to `run_script`. With a read tool that returns text,
a script can reduce two results to one count.

```python
import asyncio
first, second = await asyncio.gather(tool_read(path="one.txt"), tool_read(path="two.txt"))
{"total_characters": len(first) + len(second)}
```

Verona checks permission for `run_script` and checks every proposed tool
operation separately. A host call returns its redacted structured value
when present, otherwise its text. Tool failures and denials raise
`RuntimeError`. Adjacent read-only requests can run in parallel. Writes
run alone. The script sees replies in request order, including the full
redacted content when a large journal result spills to storage.

Each host call has its own journal record, anchored to the current attempt
and linked to the script. The next model request receives the final value
as JSON or the script failure. Intermediate records remain available to
transcript readers. Scripts can use ordinary advertised functions. They
cannot call another script, change scopes, activate tools or skills,
manage the plan or ask the user a question directly. Fetch pages without
a prompt. A prompted fetch starts a separate model invocation, so the
script scheduler refuses it even if a hook supplied the prompt. When a
summarizer is available, call `web_fetch` directly with an input such as
`{"url":"https://example.org/news","prompt":"List the dates."}`.

The script's execution clock pauses during host calls. Each child has
the usual tool timeout, and session and scope wall clocks keep running
throughout. Scripts use no additional model turns. Supply the same setup
on reopen. A changed script tool selection disables both handles for
the existing epoch. Replaying recorded results runs no tools. The agent
loop currently uses live suspensions only. It cannot resume a paused
interpreter across a process restart.

## Handle a script directly

Call `Runtime::start(source, limits)`. A script can request independent operations together.

```python
import asyncio
first, second = await asyncio.gather(read(path="one.txt"), read(path="two.txt"))
{"total_characters": len(first) + len(second)}
```

Write each request as an awaited function call with keyword arguments or a single dictionary. Use JSON-compatible values with string keys, signed 64-bit integers and finite floats. A tuple becomes a JSON array. Return a value as the final expression. Printed text is discarded.

`Step::Suspended` exposes proposed operations through `Suspension::calls()`. Check tool availability, arguments and permission separately for every call, including unknown names. The host can dispatch independent permitted calls in parallel. Supply one `HostReply` at a time in the listed order using `resume`. An error reply raises a Python `RuntimeError` that the script can handle. The interpreter continues once every result in the batch is available. `Step::Complete` carries the final JSON value.

The host sets memory, execution time, recursion and cumulative host-call limits. Time waiting for the host is excluded. Each advance starts an isolated worker. The worker enforces interpreter limits and shuts down at the next suspension, completion or failure. The Rust interface blocks during that work, so call it from a blocking worker in an asynchronous application.

## Browse typed tools

Use `verona_script::stubs::ToolStubs::from_registry(&registry)` with the
host-selected registry. Stubs omit native tool families because scripts
cannot record a mode's checked result. A preserved ordinary default such
as `read` stays available. Each selected tool keeps its registry origin
and qualified name. Offer the model just the next requested level.

1. `stubs.origins()` lists built-in tools and the available extension and
   MCP groups.
2. `stubs.names(&origin)` lists local names within one group.
3. `stubs.get(&origin, "read")` returns a single tool's Python function,
   type declaration, qualified name and separate untrusted description.

For a JSON conversation, `stubs.browse(&query)` returns one page. Begin
with `{"kind":"origins"}`. To inspect a built-in, request
`{"kind":"names","origin":{"kind":"builtin"}}` and then
`{"kind":"tool","origin":{"kind":"builtin"},"name":"read"}`.
Unknown paths return `None`.

For example, an object schema with a required string `path`, optional
integer `count`, and no other properties might produce this declaration.

```python
async def tool_read(*, count: int = ..., path: str) -> str: ...
```

Use the listed function name and calling convention. A name containing a
hyphen needs an escaped identifier. Typed functions take keyword arguments
unless the declaration shows a positional dictionary. The dictionary form
preserves JSON keys such as `from` or `file-name` and handles alternatives
with different fields. The checker sees all declarations. The script sees
no generated Python implementation and runs no schema descriptions.

For nested and positional dictionaries, the generated declarations use
the [TypedDict backport](https://typing-extensions.readthedocs.io/en/latest/#typing_extensions.TypedDict).
Extra keys are allowed by default. An `additionalProperties` schema types
their values, while `false` closes the dictionary. Pattern keys are checked
by the original JSON Schema validator. These declarations run only in the
worker's type checker and require no Python packages on the host.

A nested schema with `properties` or `required` can accept a number,
boolean, array or null unless it also requires an object. The checker
keeps these values open. It leaves per-position constraints for arrays
with `prefixItems` to the original validator as well.

Array arguments accept Python lists and tuples, including nested mixtures.
Each tool that accepts arrays has one private type alias for these inputs.
Array results always arrive as mutable Python lists.

Install the snapshot with `runtime.with_stubs(stubs)`. Monty checks the
entire script before the first operation, so a bad argument in a later
line can prevent an earlier call. The adapter maps checked calls back to
qualified names and validates arguments against the original JSON Schema
without coercion. Constraints such as lengths and patterns, recursive
types and dynamically produced values can require that runtime check.
Every call still needs the host's ordinary permission and dispatch path.

A typed snapshot requires the same tool bindings and schema revision on
restore. Plain scripts keep their existing behavior when the host omits
`with_stubs`.

## Save a suspension

`Suspension::snapshot()` saves the Monty dump, remaining calls and any replies already supplied. Protect these bytes like private session data. The keyed authentication tag detects changes but leaves the contents readable. `Runtime::restore` verifies the tag and runtime version and enforces the tighter of saved limits and current ceilings. A stricter time ceiling starts an isolated worker to read Monty’s [saved execution clock](https://docs.rs/monty-proto/1.7.0/monty_proto/pb/struct.WorkerEvent.html#structfield.feed_execution_micros). An exhausted execution fails before any pending call is exposed. Reopening a saved call does not tell the host whether another process already dispatched it. Verify the operation's recorded status before issuing any side effect.

## Verify the backend

`cargo test --locked -p verona-script` runs the offline invariants. CI also runs the following command. It installs a hash-checked wheel into a temporary environment and exercises real worker limits, concurrent calls, a second-process restore and ten authorized
reads in a single agent-loop script. The engine test inspects the reopened
journal and the next provider request.

```sh
python3 crates/verona-script/tests/worker/check.py
```
