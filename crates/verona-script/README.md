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

Pass the trusted absolute path to `MontyRuntime::new` along with a private random 32-byte snapshot key. The constructor checks for worker version 1.7.0. Keep the executable and key under the host's control. The host must supply the same key after a restart.

## Handle a script

Call `Runtime::start(source, limits)`. A script can request independent operations together.

```python
import asyncio
first, second = await asyncio.gather(read(path="one.txt"), read(path="two.txt"))
{"total_characters": len(first) + len(second)}
```

Write each request as an awaited function call with keyword arguments or a single dictionary. Use JSON-compatible values with string keys, signed 64-bit integers and finite floats. A tuple becomes a JSON array. Return a value as the final expression. Printed text is discarded.

`Step::Suspended` exposes proposed operations through `Suspension::calls()`. Check tool availability, arguments and permission separately for every call, including unknown names. The host can dispatch independent permitted calls in parallel. Supply one `HostReply` at a time in the listed order using `resume`. An error reply raises a Python `RuntimeError` that the script can handle. The interpreter continues once every result in the batch is available. `Step::Complete` carries the final JSON value.

The host sets memory, execution time, recursion and cumulative host-call limits. Time waiting for the host is excluded. Each advance starts an isolated worker. The worker enforces interpreter limits and shuts down at the next suspension, completion or failure. The Rust interface blocks during that work, so call it from a blocking worker in an asynchronous application.

## Save a suspension

`Suspension::snapshot()` saves the Monty dump, remaining calls and any replies already supplied. Protect these bytes like private session data. The keyed authentication tag detects changes but leaves the contents readable. `Runtime::restore` verifies the tag and runtime version and enforces the tighter of saved limits and current ceilings. A stricter time ceiling starts an isolated worker to read Monty’s [saved execution clock](https://docs.rs/monty-proto/1.7.0/monty_proto/pb/struct.WorkerEvent.html#structfield.feed_execution_micros). An exhausted execution fails before any pending call is exposed. Reopening a saved call does not tell the host whether another process already dispatched it. Verify the operation's recorded status before issuing any side effect.

## Verify the backend

`cargo test --locked -p verona-script` runs the offline invariants. CI also runs the following command. It installs a hash-checked wheel into a temporary environment and exercises real worker limits, concurrent calls and a second-process restore.

```sh
python3 crates/verona-script/tests/worker/check.py
```
