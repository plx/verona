# Tear or Turmoil for the Verona writer?

**Recommendation for [#526](https://github.com/plx/verona/issues/526) — retain Turmoil for this workload.** Both runners found the deliberately introduced loss of steering input in interruption-first schedules. Both replayed the original failure and the repaired scenario. Tear's recorded actor choices help explain a race, but this workload still needs a custom ready-queue driver, an external executable, and replay checks outside Tear. I found no separate verification boundary here that justifies maintaining two runners.

This branch is disposable evidence for [#525](https://github.com/plx/verona/issues/525). Keep it off main. The project owner still selects the scope in #526. No conditional issue or feature contract in [#524](https://github.com/plx/verona/issues/524) is activated by these results.

## Reproduce

Run in a clean checkout of this evidence commit. The build fetches the pinned Tear tree and any missing Cargo sources. All trials use scripted tools in temporary directories and need no provider credentials. The usual Cargo target is for the unchanged engine. A temporary copy of tracked sources under `target/525/` gets the single mutation in [build.py](build.py) and its own Cargo target. The build leaves two isolated E2E executables, `target/525/fixed` and `target/525/mutant`.

```sh
# Read and validate the retained evidence offline.
python3 -B comparison/525/verify.py

# Build, replay the archived original and reduced failures, and confirm repairs.
CARGO_BUILD_JOBS=4 python3 -B comparison/525/build.py
python3 -B comparison/525/trial.py target/525/replay --saved

# Regenerate everything in a fresh directory, including the timed samples.
python3 -B comparison/525/trial.py target/525/fresh
python3 -B comparison/525/verify.py target/525/fresh
```

The [run index](evidence/index.json.gz) gives commands, inputs, return codes, trial counts, durations, identities and coverage. Read it with `gzip -dc comparison/525/evidence/index.json.gz`. The [compressed JSON lines](evidence/observations.jsonl.gz) retain individual normalized traces, outcomes and Tear schedules. Filter by `run` to match the index. [Replay inputs](evidence/tokens.json) preserve both witnesses and the checker control. Hashes in [SHA256SUMS](evidence/SHA256SUMS) cover those three artifacts. Workload clocks are virtual. Only profiling, the equal-time budgets and a subprocess watchdog use real time.

### Pins

- Verona [7ad5980](https://github.com/plx/verona/commit/7ad5980d88f1697f81d86418d4dd5628cf4f2e79), including the [original simulation helper](https://github.com/plx/verona/blob/7ad5980d88f1697f81d86418d4dd5628cf4f2e79/crates/verona-testkit/src/simulation.rs) and [#289 scenario](https://github.com/plx/verona/blob/7ad5980d88f1697f81d86418d4dd5628cf4f2e79/crates/verona-testkit/tests/e2e/interleavings.rs). Its four interleaving tests passed unmodified before the trial.
- Tear CLI 0.3.1 and Rust host/protocol 0.1.0 at [0261c08](https://github.com/anomalyco/tear/tree/0261c0888f33ab2eee27bf56910f56ae65d57de7), the upstream dev tip checked on 2026-12-12. CLI built with its own lock. The disposable core dev-dependency adds only the two pinned MIT crates to Verona's lock.
- [Turmoil 0.7.2](https://github.com/tokio-rs/turmoil/tree/4709a564ed8908b2dec57bbe993757ec0d25fa6f), [Tokio 1.54.1](https://github.com/tokio-rs/tokio/tree/b53b2001ed2ccfd9b87e32a0c6da1a1eebdc80b8) and [Proptest 1.12.0](https://github.com/proptest-rs/proptest/tree/70cf37d46b7d83393b6ed94c611f8c52209f585d) as locked.
- macOS 27.2.1 build 26B131, arm64, Apple clang 21.0.0, rustc 1.100.1 (20ddd01716a87c0fcf06ae4752d85a4abc15bcdf), cargo 1.100.1 (3acc79c0c), Python 3.15.0. Unoptimized dev/test builds with debug info and incremental compilation disabled. Only this platform was measured.

## What ran

The [shared workload](../../crates/verona-testkit/tests/e2e/interleavings/comparison.rs) uses the existing core-registered E2E target, `Scenario::start`, scripted provider, real `AgentLoop::run`, tool registry and scheduler, steering handle, SQLite journal, filesystem objects, fixture IDs and clock. A read-only probe returns its early result and its sibling waits for cancellation before 12 ms of virtual cleanup ending in a failure. The message and interrupt actors race once the late tool has entered. They await real replies. The generated extension varies each actor count independently from one to three, releases repeats at tool entry or cleanup entry, and returns a late success or failure after 6, 12 or 24 virtual milliseconds.

| Boundary | Turmoil | Tear |
| --- | --- | --- |
| Decision point | The existing test helper shuffles running host runtimes each 1 ms tick. One client per actor. | The CLI draws a plan and supplies a schedule. The Rust host asks `StepScheduler::pick` to choose among ready writer and command futures each poll. |
| Clock | Each simulated host gets a paused Tokio runtime. | One current-thread paused Tokio runtime advances when the actor queue is empty. The outer model takes one step. |
| Observation | Every tick, including the last. | After every actor poll inside the step. The host reports the first violation at the step's check. |
| Bound | 250 virtual ms. | 250 virtual ms and 1,024 driver iterations. |

The Tear path uses the [Rust host API](https://github.com/anomalyco/tear/blob/0261c0888f33ab2eee27bf56910f56ae65d57de7/web/book/src/content/docs/reference/rust-api.mdx) and a safe waker per actor. Using the default serial `Host::round` to await each command would miss overlap. Here a single host action drives concurrent futures. Turmoil supplies no scheduling or time services to Tear. The two share a result type and the existing journal checker. No hybrid was needed.

Neither runner controls every internal Tokio poll, `select!` tie, OS thread, SQLite write, filesystem flush, external process or network packet. No simulated sockets or filesystem were used. Replay comparisons cover event IDs, kinds, local causes and virtual ticks, actor edges and acknowledgements, outcomes, and Tear choices. They exclude real duration, temporary paths and incidental transport metadata. The full live state must equal both incremental replay and an independent SQLite reopen within each completed run.

## Checks and findings

The shared oracle runs `JournalCheck::observe` for each row and derives the stack whenever there is a context head. It verifies both operation outcomes and original invocation ownership, cancellation requests before settlement, actual cleanup start and duration, and overlap while the late tool is pending. It matches interruption acknowledgements to committed IDs and reads each acknowledged correction from the object store. Corrections remain pending and absent from the already prepared invocation. They and cancellation requests arrive at an unchanged head. This checks the late-result and stale-input distinction in [spec §§12 and 14.3](../../docs/spec/data-model.md) within one interrupted run. It leaves grant changes, proposed rewinds, scope closure, cross-session ownership and crash recovery untested.

The fixed-engine workload used 24 baseline seeds (0–23) and 72 generated trials (0–71). Tear generated the extension plans. Turmoil ran those exact plans and seed numbers. Each scheduler interprets the seed independently. The 72 draws covered 53 distinct plans, including both completion outcomes and all three cleanup delays. These samples establish the observed categories only.

| Measured condition | Turmoil | Tear |
| --- | ---: | ---: |
| Steering before interrupt / interrupt before steering, baseline | 12 / 12 | 12 / 12 |
| Both first requests in flight together, baseline | 23 / 24 | 21 / 24 |
| Steering sent during cleanup, baseline | 3 / 24 | 5 / 24 |
| Repeated steering / repeated interrupt, extension | 47 / 48 | 47 / 48 |
| Steering / interrupt sent during cleanup, extension | 31 / 31 | 38 / 37 |
| Late successful result / late failure, extension | 31 / 41 | 31 / 41 |
| Distinct durable command-kind sequences, extension | 37 | 38 |
| Baseline / extension event prefixes checked | 528 / 1,728 | 528 / 1,728 |
| Rejected commands, empty trials or invariant failures across the 96 positives | 0 | 0 |

Tear made 144 actor choices over the baseline seeds and 832 over the generated trials. A choice means two or more futures were runnable. The writer can wake and acknowledge one action before another sender runs, or both senders can overlap. Scheduling the actual futures preserved the race. These counts do not imply that every internal runtime task is under Tear's control.

**Schedule choice mattered.** The main Tear runs use `--schedule random`. A separate 16-seed control with the default order always delivered steering first, with no overlap between the two pending commands. The writer still had a late probe outstanding. With `--schedule pct:2` on those seeds, 4 of 16 delivered interruption first and 5 overlapped both requests. Action generation alone would give an incomplete comparison.

### Two independent negative controls

**Observer calibration.** The original row swap moves a start ahead of the request causing it and preserves sequence numbers. Both stopped at row 11, with 10 rows verified. The Tear checker saw this inside the first model step. The replay with the swap disabled checks all 22 baseline rows. This checks the oracle independently of race discovery.

**Execution mutation.** An isolated copy of `RunInput::apply` ends message acceptance one phase too early. Once interrupted, it drops a synthetic steering message and its reply instead of draining input during cleanup. This changes the actual session writer in the disposable test build only. Each runner completed all 16 baseline seeds on that build. Every interruption-first case failed and every steering-first case passed. Dropped commands leave no receipt, while the live and replayed states still agree. The independent input check is what detects the loss.

| Mutation evidence | Turmoil + Proptest | Tear |
| --- | --- | --- |
| Failures / baseline seeds | 8 / 16 | 9 / 16 |
| Failure identity | `input-lost-during-cleanup` | `assert:input-lost-during-cleanup` |
| Original generated witness | Scheduler seed 21, two messages, one interrupt, both messages lost | Trial seed 6925011312604292260, two messages, one interrupt, both messages lost |
| Reduced witness | Seed 11, one message, one interrupt, message lost | Same plan, three scheduling deviations reduced to zero, second message lost |

Both searches start with generator seed 525. Tear found a failure on the second draw. Its shrink report counts 13 attempts and the host saw 12 actions. The trial remained one model step. Proptest recorded ten executed cases including a final confirmation of its reduction. These are separate generators and reduction procedures. Each reduction retained the failure class while changing the exact symptom. Preserve the original regression input as well as the smaller witness.

### Replay boundaries

Each original and reduced witness was run in three fresh processes per build and runner. Tear also used `--twice` in each process. All targeted faulty replays reproduced the recorded symptom. All fixed replays had the same inputs and actor boundaries, successful acknowledgements, complete journals and matching replayed state. Correct Tear replays had no unmatched choices. Four additional seeds from each positive workload and runner reproduced their traces in fresh processes.

**Check the test identity separately.** The [stateful token format](https://github.com/anomalyco/tear/blob/0261c0888f33ab2eee27bf56910f56ae65d57de7/crates/tear-mbt-core/src/tape.rs#L566-L577) carries no identity. In two deliberate wrong-test controls the CLI applied the extension token to the baseline in the same faulty executable. Both reported a pass, identical replays and `staleToken=false`. They ran a different plan. The original had three unmatched decisions and the reduced one had zero. Store the test name, input, failure identity, trace and revision alongside any token. The CLI's zero-time control returned inconclusive. This experiment's Turmoil batch driver can return success on an empty batch. The driver requires positive observation counts and executed steps before giving either runner credit.

## Cost and disposition

The trial's [Turmoil adapter](../../crates/verona-testkit/tests/e2e/interleavings/comparison/turmoil.rs) is 115 lines including its batch and Proptest reduction driver. It uses the existing ~80 lines of simulation setup and error reporting. The [Tear adapter](../../crates/verona-testkit/tests/e2e/interleavings/comparison/tear.rs) is 203 lines including an actor executor, wake management, scheduler hook, generated action definitions and host protocol glue. Both use 477 lines of shared fixture, evidence and oracle code, plus the existing checker. These are physical line counts including comments and blanks. The separate Python build, qualification and evidence scripts belong to this experiment. No changes to the normal engine are required for either runner.

### Local timing

Four paired 10-second windows per runner alternated which runner went first. One process at a time exercised the same fixed baseline. The launch measurements include process setup and teardown. The zero-work commands serve as launch controls only. Warm duration measures the fixture through its report inside a timed batch, excluding each batch's first case. The end-to-end budget includes writing traces and can overrun while the last trial finishes.

| Metric | Turmoil | Tear |
| --- | ---: | ---: |
| Median zero-work command | 8.8 ms | 31.9 ms |
| Median single-trial command | 516.8 ms | 615.1 ms |
| Median warm trial | 374.6 ms | 424.5 ms |
| Completed trials per window | 25, 29, 20, 17 | 23, 21, 23, 19 |
| Total trials / elapsed | 91 / 40.74 s | 86 / 40.80 s |

Both test executables include both adapters. These samples measure the chosen invocation paths on a shared development machine with real SQLite and object-store I/O. Background builds, storage latency, tracing and launch overhead can change the counts. Treat the timings as descriptive. Both reached both orders within their total budgets.

Turmoil already runs in the regular Rust test process. A failing seed and virtual tick can identify a narrow regression if the plan, generator version and trace are retained. Tear also records named runnable sets, alternative picks and a machine-readable assertion. It needs a separately pinned CLI, explicit schedule strategy and a maintained adapter for this async workload. The CLI's nominal pass or fail alone is insufficient. Even the reduced case can lose detail. The launch and replay wrapper would add CI maintenance without removing the need for the existing journal oracle. No Linux build of this prototype or cross-platform replay was attempted.

For the tested scope, keep the existing helper and checker. Carry forward the independent receipt, cleanup and replay checks, and the habit of retaining originals alongside minimized witnesses. No production changes or simulation removal are needed. Consider a new trial if a future workload needs explicit, portable actor choices across a real multi-host application and has a representative fixture. Require a replay wrapper that checks identity and sufficient coverage. Separate product decisions and feature gates stay with their owners.
