# A headless review with scoped resources

On this ten-line file, publishing the advanced reader and including the short
manual when the command opened took the fewest requests. Deferring the
reader reduced the first request **only when the session already offered
tool discovery**. Keep the ordinary reader available and choose exposure
according to how often a task will need the mode. This experiment gives
no evidence of a model preference.

## Repeat the review

The [engine tests](../../crates/verona-core/tests/engine_api/resources.rs)
use a [local package and input](../../crates/verona-testkit/tests/scoped-resources/)
and a scripted provider. After fetching the locked build inputs, run from
the checkout on a supported Unix host. No provider account is needed.

The test host registers the reader family explicitly. A normal `read`
continues to work without a package. See [package discovery](../configuration.md#native-package-discovery)
for host configuration, [typed preview](../user-guide.md#list-and-invoke-slash-commands)
for offline inspection and [mode registration](../user-guide.md#defer-tool-definitions-in-an-embedding)
for the embedding API.

```sh
cargo test --locked -p verona-core --test engine_api -- \
    resources:: children::preamble::a_matching_reader_needs_the_named_mode_in_the_child_profile \
    commands::typed_commands::the_recorded_preview_and_literal_load_survive_correction_fold_and_replay \
    --nocapture --test-threads=1
cargo test --locked -p verona-core --lib -- \
    prepare::tools::tests::modes:: prepare::render::tests:: \
    scheduler::tests::arguments::native:: scheduler::tests::native::views::
```

The supervised case is ignored until a matching isolated worker is
available. To include it, build the worker in the same target directory
and repeat the series three times. Leave the sandbox enabled.

```sh
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked --manifest-path crates/verona-sandbox/nono/Cargo.toml
export VERONA_TEST_NONO="$CARGO_TARGET_DIR/debug/verona-nono"
for trial in 1 2 3; do
    cargo test --locked -p verona-core --test engine_api -- resources:: --include-ignored --nocapture --test-threads=1 || exit 1
done
cargo test --locked -p verona-core --lib -- scheduler::tests::packaged:: --include-ignored
```

## What the provider sees

1. Start a session, ask for line one through `read` and get `fn send() {`.
   In a deferred case the request contains neither the matching schema nor a
   manual fragment. The eager control advertises `read_matches` at startup.
2. Enter the typed command with `{"path":"src/retry.rs"}`. Depending on the
   case, the command supplies the whole manual or the script asks `load_skill`
   for the `windows` section. A deferred run then searches for `read.matches`.
   The request that **follows** a successful search carries the callable input.
3. Match the literals `retry` and `limit` with one line of context on either
   side. Hits 3 and 5 share one window, lines 2–6. Hit 10 ends the file,
   so the other window covers lines 9–10. Only the separate worker run
   asks `review__report` to count `[3,5,10]`. Its checked answer is
   `3 matching lines`.
4. Deliberately offer `"three"` for the outcome's `lines`. The refusal
   identifies `#/lines` and leaves the attempt open. Submit the array,
   approve the lifecycle change and check the folded result. Repeat in a
   new scope, including the same repair. The second attempt cannot use
   definitions or fragments local to the first.
5. Suspend the writer, change the file and open the project again for
   reading. Match every recorded request to the provider's bytes and
   source map. Resolve the evidence call in its own attempt and inspect
   the original operation with two templates, twice each.

## Disclosure costs

The columns count UTF-8 bytes of the scripted provider's serialized request
bodies, including history, schemas and source references. Total includes the
two opening requests, both reviews, both repairs and both returns to the
parent. The counts exclude responses, transport framing and local inspections.
They cannot predict billing by a particular provider.

| Reader | Guidance | First request | First review | Second review | Requests | Total bytes |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Inline | Whole on entry | 10,201 | 53,509 | 55,145 | 10 | 129,667 |
| Inline | Section on demand | 10,201 | 66,345 | 68,390 | 12 | 155,748 |
| Deferred | Whole on entry | 10,514 | 75,193 | 77,238 | 12 | 174,070 |
| Deferred | Section on demand | 10,514 | 88,564 | 91,018 | 14 | 201,221 |
| Inline, existing discovery | Section on demand | 11,173 | 71,205 | 73,250 | 12 | 167,412 |
| Deferred, existing discovery | Section on demand | 10,514 | 88,564 | 91,018 | 14 | 201,221 |
| Deferred plus helper | Section on demand | 10,860 | 109,049 | 111,912 | 16 | 243,292 |

In the small catalog, the inline definition occupies 760 bytes. Introducing
discovery adds `tool_search` (430 bytes), `call_tool` (406 bytes) and
guidance. Including surrounding JSON, the opening request grows by 313
bytes. In the control a second tool is already deferred and never called.
Deferring the reader then saves 659 bytes at startup, but adds 33,809 bytes
overall when both reviews use it. Loading a single section costs an extra
turn per scope. The short manual and two guaranteed uses make this a poor
workload for amortizing discovery. A larger catalog with rare use could
reverse the tradeoff.

For a concrete comparison, keep discovery available and vary only how
many sessions end after the initial ordinary read. Subtract both reviews
from each total. The two opening requests cost 22,957 bytes inline and
21,639 deferred. At a saving of 1,318 bytes per short session, it takes
**26 short sessions** to offset the extra 33,809 bytes in one session
with two reviews. This comparison uses only those two traces. It excludes
cache pricing, response size and latency.

### Elapsed time

On an arm64 Mac with Rust 1.100.1, three serial runs gave these medians
in seconds, with the observed range in parentheses. Startup runs from
package preparation through the first two requests. Cold and warm time
each cover one entire typed review through the next idle parent turn,
including discovery, the rejected finish, approval and the repair. The
second review starts in another scope of the same session. Inspection
and compilation are excluded.

| Case | Startup | Cold | Warm |
| --- | ---: | ---: | ---: |
| Inline, whole | 0.44 (0.43–0.53) | 0.58 (0.52–0.62) | 0.58 (0.55–0.70) |
| Inline, section | 0.48 (0.42–0.49) | 0.71 (0.65–0.79) | 0.88 (0.55–1.71) |
| Deferred, whole | 0.54 (0.44–0.58) | 0.80 (0.78–0.84) | 0.77 (0.65–0.79) |
| Deferred, section | 0.47 (0.42–0.47) | 0.74 (0.70–0.81) | 0.68 (0.59–0.68) |
| Inline, existing discovery | 0.50 (0.47–0.56) | 0.82 (0.74–0.91) | 0.53 (0.52–0.54) |
| Deferred, existing discovery | 0.47 (0.45–0.58) | 0.83 (0.79–0.87) | 0.79 (0.64–0.83) |
| Deferred plus helper | 0.45 (0.41–0.58) | 0.90 (0.85–1.22) | 0.79 (0.73–1.18) |

Each configuration produced identical byte counts in all three runs.
These trials share the host with other work. Scheduling differences and
extra history on the second pass make a speed ranking unreliable.

## Correctness and retained views

All seven configurations completed both attempts per run. Each session
had one ordinary read, two matching reads, two rejected outcome submissions
and two successful repairs. Section cases made two manual loads. Deferred
cases made two searches. There were zero discovery misses and no unintended
invalid tool calls. The separate helper case invoked two supervised
processes. The two outcomes named `matches-1` and `matches-2` respectively
and contained the same three checked line numbers. After folding there
were no active attempt grants or local loads.

The [outcome contract](../../crates/verona-testkit/tests/scoped-resources/review/findings.json)
requires a nonempty evidence ID and an array of positive line numbers.
A separate assertion in `verify_receipts` resolves each ID to a completed
matching read in that same attempt. A host that needs this relationship
enforced at submission would have to check it explicitly.

The existing window selection covered every requested line. The only
repairs corrected the shape of the outcome. Keep multi-range input
deferred until a workload shows a repeated need for disjoint selections.
Adding the helper cost two requests and 42,071 bytes across two reviews.
That comparison includes another definition, two exchanges and the history
they add. It cannot isolate process startup. Measure startup separately
before considering a resident worker.

Each attempt retained the exact source slices for both windows, including
their line endings. After folding, the parent request kept the evidence ID
and dropped the matching source text. Inspection gave these headings for
the same two windows.

| Plain view (309 bytes) | Mock XML view (407 bytes) |
| --- | --- |
| `Lines 2–6 (hits 3, 5)` | `<window lines="2-6" hits="3,5">` |
| `Lines 9–10 (hits 10)` | `<window lines="9-10" hits="10">` |

The plain heading puts hits in parentheses. The tagged version labels
both fields and costs 98 more bytes across the full display. Both preserve
the literal source text `</window> & reconnect` inside a fenced block.
Treat mock XML as display text. Parsing it as a document would mistake
source content for markup. Neither inspection advanced the journal, sent
a request or launched another tool.

The deferred section runs with and without the helper also export the
folded session into an empty project store. The test drops the live
templates and removes the original project before binding the command
and both views from the restored package. The command revision, request
bytes and source maps still match. A third inspection reproduces both
views byte for byte without a copy of the source file.

| Separate check | Observed result |
| --- | --- |
| A mode has no explicit exposure setting | Messages and Responses use `read_matches` in the definition and in call history. A forced choice on a compatible model uses the same name. The recorded binding selects `read.matches`. |
| Last hit exceeds the line limit | The scan stops after line 9. One window was captured and shown. Later input remains unknown. |
| Display limited to 475 bytes | All ten lines were scanned. The view shows one window, identifies one omission and retains both windows. |
| Result requires at least two windows | A single complete window can be displayed under a tighter budget. A one-window result still fails the original contract. |
| Declaration replaced on disk | The bound command still renders the captured goal. A late tool reply cannot select a replacement revision even with the same projected schema. |
| Child profile selects only `read` | The matching cue and both discovery tools are absent. A guessed call fails without a matching read. Listing `read.matches` too permits discovery and one call. |
| Permission revoked after discovery | The call is denied before the implementation runs. |
| Approved write in a typed command | The effect file contains one line after the corrected finish folds the scope. It still contains exactly that line after the command changes and the session reopens. |
| Process interrupted after a marker write | The test-only process leaves one marker and one terminal disposition with unknown effects, including after reopening. The packaged counter itself has no write grant. |
| View fails after an effect | The write stays complete. Reinspection with a compatible renderer preserves the original evidence and never repeats the write. |

The separate checks use the [child profile](../../crates/verona-core/tests/engine_api/children/preamble.rs),
[typed command](../../crates/verona-core/tests/engine_api/typed_commands.rs),
[mode](../../crates/verona-core/src/prepare/tools/tests/modes.rs),
[argument](../../crates/verona-core/src/scheduler/tests/arguments/native.rs),
[worker](../../crates/verona-core/src/scheduler/tests/packaged.rs),
[rendering](../../crates/verona-core/src/prepare/render.rs) and
[view](../../crates/verona-core/src/scheduler/tests/native/views.rs)
regressions alongside the engine experiment. See the
[acceptance scenario](../spec/resources/README.md#headless-experiment).
