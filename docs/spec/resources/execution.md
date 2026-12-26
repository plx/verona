# Supervised execution of packaged tools

**Design proposal** · [Design index](README.md) · [Tracking issue #1573](https://github.com/plx/verona/issues/1573)

The first external backend runs one prepared executable for one call. Existing built-ins can stay in process and MCP keeps its transport. All three enter through the scheduler. A process boundary helps supervise failure. Only enforced restrictions limit what a child can do.

## Bind, authorize, launch

A static declaration selects a supported platform and architecture, protocol version, package-relative executable, fixed arguments, working directory policy and required capabilities. Reject ambiguous matches. Prepare dependencies separately and record the runtime identity with the [package revision](packages.md). Discovery and invocation perform no installation. A wrapper is allowed, with the same trust requirements as a binary.

1. Resolve the request's [mode](tools.md) and canonical input. Verify that the selected operation and implementation are still permitted. If a before-tool hook edits arguments, validate and authorize the final arguments before launching. Refusal starts no worker. Keep handler ordering and veto policy with [hooks](../../../crates/verona-hooks/README.md). Merely installing a tool registers no hook.
2. Build a launch plan through [verona-exec](../../../crates/verona-exec/AGENTS.md). Separate the immutable package and declared resources, authorized workspace, fresh temporary output area and any explicitly approved state. Set the working directory explicitly. Pass no model data through shell interpolation. Start with only required environment variables, handles and specifically approved credentials. Filter secrets last. No implicit network, inherited login environment or parent descriptors.
3. Compare requested restrictions with the selected backend's actual guarantees. Enforce filesystem and network policy through the existing permission and sandbox paths. Refuse if required isolation cannot be supplied. A manifest's read-only or concurrency claim is untrusted. Apply host concurrency limits and report which controls were enforced without exposing secrets. No general claim of portable CPU or memory isolation.
4. Bind the process to the operation and attempt. Use [verona-process](../../../crates/verona-process/AGENTS.md) for process-tree ownership, cancellation, timeout, drop and cleanup even when the leader exits early. Drain stdout and stderr concurrently while writing stdin. Bound each stream, runtime, temporary storage and outstanding work. On a limit, stop the tree and settle the operation once. Await cleanup before releasing ownership. No background jobs or cross-scope worker reuse.

## Proposed `json-stdio/v1` contract

Use one UTF-8 JSON document on each protocol stream. Close stdin after the request. Read stdout to EOF, allowing surrounding JSON whitespace only. No banners, extra values, progress frames or content sniffing. The host constructs the envelope and correlates the response with its own operation. The caller controls only `arguments`. The following small transform needs neither files nor a network.

```json
{"version":1,"call":"c7","mode":"default","arguments":{"items":["a","b"]}}
```

Exit zero and return exactly one tagged response. On success, require `value` even if its schema permits null. On a defined domain error, return an error instead of a value. Bound and check the error code, explanation, optional argument pointer and manual reference. Treat explanatory text as untrusted data.

```json
{"version":1,"call":"c7","status":"ok","value":"a, b"}
```

```json
{"version":1,"call":"c7","status":"error","error":{"code":"empty","argument":"/items","message":"Supply at least one item."}}
```

A string success value is the convenient text case. It needs no second transport. Keep stderr bounded and separate for authorized diagnostics. Do not put raw stderr, arguments, command lines, returned secrets or untrusted paths into logs. Validate any future artifact handle against a host allocation and recheck access on retrieval. Never open a path named by arbitrary stdout on the child's behalf.

## Completion and effects

| Observation | Recorded disposition | Safe response |
| --- | --- | --- |
| Invalid input, denial or inability to start | Rejected or launch failure, execution did not start | Give a repairable reason |
| Zero exit and valid error | Domain failure | Preserve the domain code and any known effects |
| Zero exit and valid success | Checked result | Capture before [presentation](views.md) |
| Nonzero exit, crash, extra bytes, wrong call/version, malformed or schema-invalid success | Execution, protocol or output-contract failure | Never accept the purported value as a checked success |
| Deadline, cancellation, lost worker or stream overflow | Interrupted with reason | Record whether execution began and what remains unknown |
| Display fails after capture | Presentation failed | Keep the original disposition and fall back |

Record completion and effect certainty separately. A timeout after a write may leave completion unknown. Cancellation and folding do not undo external effects. Never retry an uncertain mutation automatically. Require independent reconciliation or a verified idempotency mechanism before any future retry policy. Replay, redisplay and inspecting a frozen request launch nothing.

Use existing operation and terminal result handling. Keep diagnostics and effect uncertainty available after a fold. Any new durable fact needs a reviewed change to the [data model](../data-model.md) before implementation. [#273](https://github.com/plx/verona/issues/273) owns background operations and late results.

## Supervision fixtures

Run an offline helper with quoted and multiline arguments, a second response, a wrong correlation, a failing exit after valid stdout, malformed UTF-8, oversized simultaneous output and a descendant that holds a pipe. Exercise denial, changed package, unavailable sandbox, rewrite to a denied path, timeout, cancellation and a marker written before termination. Assert no launch on refusal, no orphan on supported backends, a single terminal result, no leaked diagnostics and no second write on replay. Reuse process regression coverage and track platform limitations with [#1446](https://github.com/plx/verona/issues/1446).
