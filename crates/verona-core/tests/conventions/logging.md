# Logging inventory

For a new call, follow [Add a diagnostic](../../../../docs/logging.md).
Use `just conventions-report` to see the exact backend sites in your
checkout. Compare a changed site and its inputs with the
[reviewed uses](rules/r9/infrastructure.rs).

## Adoption check (#1077)

At [a787e3d2](https://github.com/plx/verona/tree/a787e3d278ce3fdc5b3c5520e351ada8ed4326df),
none of the 81 temporary uses in [#1166](https://github.com/plx/verona/pull/1166)
remained in the baseline. Of the original 22 events, 21 moved to checked
calls. [#1170](https://github.com/plx/verona/pull/1170) retired raw content
logging. Byte and line counts remain available. Four CLI discovery and
socket notices also moved from direct stderr writes to checked events.
All four local span constructors and three late updates use the facade.

R9 reported 363 reviewed source uses and 13 declarations. Each permission
covers an exact site and count. A new backend call in the same function
still fails the check.

| Boundary | Uses | What to check |
| --- | ---: | --- |
| Facade and macro expansion | 64 | Only projected fields and literal metadata reach the backend. Check the first observer before scrubbing. |
| Subscribers and filters | 34 | Check scoped delivery, the one-way log bridge and both final writers. |
| SDK setup and context | 13 | Preserve opt-in, committed parents and operation propagation. |
| Private exporter | 46 | Check complete span names, attributes and status. The line scrubber never sees them. |
| Tests and benchmarks | 206 | Keep observation, negative stimuli and comparison calls out of production. |
| Cargo declarations | 13 | Check seven normal and five development backend dependencies plus the facade's macro dependency. |

A call can keep its spelling while an upstream binding changes. For
example, changing the value assigned to `model` can affect `chat {model}`
without changing the template. Check the finished spans separately.

```sh
bazel test //crates/verona-telemetry:unit_tests --test_arg=--exact --test_arg=export::tests::only_reviewed_metadata_reaches_the_exporter
```

The engine and CLI tests below also compare retried work with the
final diagnostics and the caller's result.

## Logging inventory before adoption

[The starting tree](https://github.com/plx/verona/tree/fda1698524ed7b30065264cdeb7eaf2ea6a8408d)
already contains the checked facade. The tests and report added in
[#1066](https://github.com/plx/verona/issues/1066) leave production sources
and dependencies unchanged. The rest of this page describes that starting
point for [#1053](https://github.com/plx/verona/issues/1053).

### Repeat the inventory

Use the commit that landed #1066 for the original list. Run the same
commands on a later checkout to find new candidates.

```sh
cargo test --locked -p verona-core --test conventions -- --ignored --exact scan::logging::inventory --nocapture
just conventions-report
cargo test --locked -p verona-telemetry
cargo test --locked -p verona-core --test engine_api telemetry
cargo test --locked -p verona-cli --test run telemetry
```

Each tab-separated candidate gives the production or test classification,
path and line, enclosing items, syntax and spelling. The conventions loader
parses inactive platform and feature branches, unit and integration tests,
examples, benchmarks and build scripts. Check the R0 file walk first.
The scanner follows simple aliases within a file and visits nested macro
tokens. Review imports, globs and re-exports at their source. It cannot
infer a method's receiver, resolve arbitrary generated code or identify
every caller of a wrapper. A `record` in the model reducer, a decision
journal `Record` and the `log` variable in CLI evaluations are unrelated.

Inspect the package names as well as their Rust aliases. Include normal,
build, development and target dependencies. The two separate manifests
below also cover the comparison example of the sandbox worker.

```sh
for manifest in Cargo.toml crates/verona-acp/tests/sdk-client/Cargo.toml crates/verona-sandbox/nono/Cargo.toml
do
  cargo metadata --frozen --manifest-path "$manifest" --format-version 1 --no-deps --all-features |
    jq -r '.packages[] as $p | $p.dependencies[] |
      select(.name|test("^(log$|tracing|opentelemetry|verona-log|verona-telemetry)")) |
      [$p.name,.name,(.rename//.name),(.kind//"normal"),(.target//"all"),.optional,(.features|join(","))]|@tsv' | sort
done
cargo tree --frozen --workspace --target all -e normal,build,dev --prefix none -f '{p}|{f}|' |
  grep -E '^(tracing|log |opentelemetry|verona-log)' | cut -d'|' -f1,2 | sort -u
cargo tree --frozen --workspace --target all -e normal,build,features -i tracing-log --depth 2
```

Repeat the graph check with `--features verona-provider-cloud/bedrock`,
`azure` and `vertex`, separately and in combination. Also inspect the
generated consumers described below. There were no local build scripts,
`include!` sources or `OUT_DIR` generators at this revision.

### Application sites

The [original count](https://github.com/plx/verona/issues/1052#issuecomment-7873121611)
still holds for direct backend calls. There are 22 events in six crates,
four local span constructors and three late writes. Targets follow the
Rust module path unless specified. Paths here omit `crates/verona-` and
`src/`. The rightmost column describes the old output, including data to
remove. Preserve the level, useful distinctions and non-diagnostic behavior.

| Owner | Site | Events and old fields |
| --- | --- | --- |
| #1068 | `provider/retry.rs`, retry loop | Three DEBUG events. Success, retry and give-up have a numeric attempt. Delay, source and reason use Debug. |
| #1068 | `provider/sse.rs`, `SseStream::poll_next` | One DEBUG message for an incomplete final event. |
| #1068 | `provider-anthropic/client.rs`, `AnthropicClient::stream` | Three DEBUG events. Sending includes model and URL, failure includes model and error, response start includes model and request ID. An absent ID is an empty string. |
| #1069 | `exec/shell_tool.rs`, `ShellTool::call` | One DEBUG event with operation ID, description and timeout. |
| #1069 | `exec/process.rs`, `run` and `feed_stdin` | Three DEBUG events for tree termination, open pipes and stdin. Two display I/O errors. |
| #1069 | `exec/output.rs`, `pump` | Two WARN events distinguish stdout and stderr failures. Both display the error. |
| #1070 | `core/loop.rs`, `AgentLoop::enter` | One DEBUG event with session ID and the old and new states. |
| #1070 | `core/diagnostics.rs` and `core/checkpoints.rs` | One WARN per site. The first includes the edit phase, path and cause chain. The second includes a capture failure chain. |
| #1071 | `cli/run/profiles.rs`, `load` | Three WARN events for rejected native and imported profiles and a partial import. They display complete problems or a path and warning text. |
| #1071 | `cli/run/setup.rs`, `git_state` | One WARN with working directory and cause chain. No repository is a separate, ordinary outcome. |
| #1072 | `telemetry/span.rs`, `finished` | One INFO event per completed local invocation or operation, under that span. |
| #1074 | `telemetry/init.rs`, `record_content` | One TRACE event on `verona::content` with kind, byte count and content. Test callers only. [#1170](https://github.com/plx/verona/pull/1170) removed it. |

The proposed #770 replay warning and #942 loader warning were absent.
The additional `provider_logging` warning in CLI setup already uses
`verona_log::warn!`. There was no application instrumentation attribute,
renamed backend, raw record builder or plain-log macro.

### Span and export paths

* **#1072.** `telemetry/span.rs` creates the INFO session root, attempt,
  invocation and operation spans. `record_outcome` writes once per call.
  `record_counts` writes each present count as a native unsigned integer.
  `within` restores the owning dispatcher. `core/api/engine/blocking.rs`
  propagates the current dispatcher and span to workers.
* **#1072 and #1073.** `core/api/engine.rs` attaches or resumes the writer.
  `core/session.rs` publishes after append. `telemetry/export/events.rs`
  selects committed inputs. `Writer` in `telemetry/export.rs` starts the
  local spans and separately constructs the four remote spans. Registration
  admits configured tool names. Frozen provider and model names pass
  through. Restrict these labels while preserving identities and counts.
* **#1073.** Review `Exporter::otlp`, `start`, `end` and the four remote
  names (`invoke_agent verona`, `attempt`, `execute_tool {name}` and
  `chat {model}`). Include `export/fields.rs`, late attributes, outcomes
  and the operation's `traceparent` sent to tools in `core/scheduler.rs`.
  Remote output never passes through the line scrubber.

### Other boundaries

* The 16 direct backend dependencies span seven members. `tracing` is
  normal in all six applications and the facade. `log` is normal in the
  facade and dev-only in telemetry. `tracing-subscriber` is normal in
  telemetry and dev-only in the facade and Anthropic. Telemetry uses
  `opentelemetry`, `opentelemetry_sdk` and `opentelemetry-otlp`. Core's
  dev SDK enables the memory exporter. None is renamed, target-specific,
  optional or a build dependency. Neither separate Cargo project declares
  a backend directly.
* Only `log-macros/emit.rs` and `emit/span.rs` generate native macro calls
  for checked events, text and spans. The facade's `lib.rs` exposes the
  expansion paths, `emit.rs` and `span.rs` forward the syntax, `scalar.rs`
  preserves native values and `Late::record` owns the checked late write.
* Telemetry `init.rs`, `init/cli.rs` and `init/scoped.rs` own dispatch,
  filters, sinks and the one global `log` to `tracing` bridge. A scoped
  subscriber alone has no global bridge. Neither `tracing/log` nor
  `tracing/log-always` was enabled. Dependency messages can still arrive.
* Direct test stimuli in telemetry's `init.rs`, `init/json_tests.rs`,
  `init/registration_tests.rs` and `span.rs` exercise native filtering,
  first use, writer escaping and redaction. `tests/global_init.rs`
  checks the bridge. `init/gate/tests.rs` and `tests/finish.rs` check
  the end of a log (#1538). Core, Anthropic, telemetry and facade observers
  require dispatch, capture or in-memory export access. Facade benchmarks
  compare a native event with a checked one. Also inspect `log/benches/compile.py`
  and `log/tests/ui/check.py` outside the Rust walk. The generated
  `observe.rs.in` deliberately sends one raw log and two tracing events as
  negative controls. No test role grants production permission.
* CLI `main::dispatch` and `run::render_result` present command outcomes.
  Trust prompts, inspection, validation, doctor and usage output answer
  the user. Keep protocol and ACP frames, progress, journal entries,
  transcripts, evaluation data and replay cassettes on their own paths.
  The fixed development warning must precede disclosure. Review the two
  socket failure reports in `serve::listen` and the discovery notices in
  `commands::registry` and `run::setup::preamble` with #1071. They use
  stderr directly and are outside the count of tracing events.
