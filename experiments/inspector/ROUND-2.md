# Lipan Inspector · round two

Part of [#144](https://github.com/plx/verona/issues/144) · [draft #1632](https://github.com/plx/verona/pull/1632) · [assignment](../../docs/tui-lipan/ROUND-2.md) · [contract](../../docs/tui-lipan/CONTRACT.md)

**Two state defects fixed, one pointer improvement, and a previous-event comparison.** The five review probes went from 2 passes to 5. The final isolated release run passed 50 tests including timing. All 14 original cases passed on this Linux host. The direct driver captured all 24 original scenes and both comparison scenes. Root verification and delivery of the image files have limitations described below. Visual approval and framework selection remain with the independent reviewer.

**Try it.** From Settings press `2`, type `g12`, press Enter, then `i` and `v`. In either session view, `i` opens Recorded settings at the applied position. The checkbox and Help describe `v`. Press it again for the original layers, or Esc from either state to dismiss. In Journal the highlight can point elsewhere.

## Run record

- Inspection began 2026-12-27 19:17:57 UTC by the host clock. Debian 13.7, Linux 6.18.64, x86_64, four CPU equivalents, 16 GiB memory limit. The mounted repository was unrelated, so I cloned the requested branch, fetched origin and switched to its tracking branch before edits.
- Clean HEAD and origin were `3bb757680df227ca8eeb1fc37495d6fc53067534`. Its parent, `plx/jdce5` and [#1606](https://github.com/plx/verona/pull/1606) were all `61207a0e4b8032fa3c953c8ed2225c913f09838f`. The application, [first report](EVALUATION.md) and matching packet were present. Independent run with one implementer. The packet, first report, root workspace, protocol and dependency policy are unchanged.
- Python 3.12.14, pinned rustc 1.100.1 (`20ddd0171`), Cargo 1.100.1, Clippy 0.1.100, rustfmt 1.11.0-stable. Locked tui-lipan 0.62.0 with default features disabled. Microsoft tui-test 0.1.2 for Linux x86_64, Alacritty backend 0.26.0, JetBrains Mono 2.304, supplied `tui-test.toml`. Tools and targets were provisioned outside the checkout.
- Release executable SHA-256 `1efca9c1064bb474dcb6c67855d0c5347d7b97b4d327203bc92786219ef4eb4d` matches both final manifests and the PTY and tty runs.

## Unmodified probes and first failures

The [five probes](../../docs/tui-lipan/probe.rs.inc) ran in temporary copies with five actual Rust results each time. No setup corrections, changed assertions or infrastructure failures in the probes. Baseline exit 101. Both subsequent runs exited zero.

| Probe | Starting behavior and first failing observation | After fixes and after feature |
| --- | --- | --- |
| Diagnostic return | **Fail** at `Ui::see`, missing `North gate`. After D1, delivery and Back, the header showed `15/24`, `R3`, `Entrance B2`, `3 active`. The focused list showed `▸ Resolved  0 / 0` and `No matches`. | **Pass** both times. Three active rows including North gate agree with R3 and B2. The permanent test also restores a conflicting checkout filter. |
| Recorded timing | **Pass**. Opening before delivery starts on loading notes, then focuses `choices`. Opening after delivery also focuses `choices`. The first reference leads to `event/2` and leaves N at 15. | **Pass** both times. No timing change needed. |
| Filter predecessor | **Fail** on the selected ID. After filtering the completed read, stepping to 10 and clearing, `Some("card/request")` differed from `Some("card/plan")`. The list showed `1 / 3`, selected USER, with `Check both entrances` and `Reading note` visible below. | **Pass** both times. The plan is selected. Its origin opens #7. |
| Resize and click | **Fail** only on row stability. After Home and End at 140×42, shrinking to 60×18 and clicking #19 correctly selected it at N=24. `Updated the note` moved from zero-based y=4 to y=14, so the final assertion got `Some(14)` instead of `Some(4)`. | **Pass** both times. Highlight #19 stays at y=4 and the boundary remains #24. This is a usability improvement beyond the selection contract. |
| Semantic row | **Pass**. Filtering Journal for `config.applied` placed `event/14` fourth of four. The reported row painted `Refresh defaults again`. Clicking selected it at N=24. Enter and activation by ID both applied 14. | **Pass** both times. No projection fix needed. |

**Why they failed.** [Return](src/client.rs) saved the entire browser, including the empty Resolved page while a reply was pending. Back overwrote the newly populated page. It now restores only the link destination and previous view. [Page](src/browser.rs) saved the pre-filter identity but lost the order needed to find a predecessor. It now retains the original unfiltered page with shared row storage and reuses reconstruction on clear. Finally, resize computed a clamped window for painting while selection reused the old top with the new cursor. Selection now uses the start painted for the previous cursor at the current size.

All three new tests failed against the unchanged logic. See [diagnostic return](src/tests/boundary.rs) and [filter and pointer journeys](src/tests/interaction.rs). The original 39 active tests remained green in that run.

## What changed since the preceding event?

The dialog compares only role, permission mode, explicit model override and ordered applied layer references. [The document builder](src/document.rs) uses the accepted current snapshot and the immutable session's last snapshot at or before N−1. It checks the nonzero position before lookup. There is no second asynchronous request or cached comparison. A pending reply cannot show older or future values. The existing position and generation checks still govern acceptance. Toggling during loading survives delivery.

| Applied position | Observed comparison |
| --- | --- |
| 1 | `No previous event` without reading zero. |
| 2 | Role and mode start at `not recorded yet` and become `main` and `default`. Layer #2 appears. |
| 12 | `Event #11 → #12`, `Mode  default → accept-edits`, `Layers  Added #12`. |
| 14 | `Event #13 → #14`, `Layers  Added #14`. The unchanged mode `plan` is omitted. |
| 15 | `Event #14 → #15`, `No recorded settings changed`. The scope transition does not count. |
| Damaged archive | At 26 and 25, `Recorded settings unavailable` identifies the unreadable position. At 24 the 23→24 comparison is empty. Returning to 26 shows no stale values. |

[Component checks](src/tests/components.rs) assert the complete nonblank lines. [Key journeys](src/tests/interaction.rs) cover the small viewport, nonzero detail anchor, filters, layer cursor, dismissal and a Journal highlight at 14 with N=12. In-memory variants cover an unreadable predecessor, absent role or override, removed and reordered layers, and two adjacent events sharing a sparse snapshot. [Controlled delivery](src/tests/boundary.rs) requests 12, 15, 12 and delivers the obsolete 12, current 12, then late 15. The loading and ready frames each resist the stale response.

### Same-frame accessibility evidence

The [local adapter](src/access.rs) exposes the real checkbox as `recorded/changes`, named “Changes since previous event”, owned by `dialog`, with host action `Toggle`. It projects Lipan's checked state. Keyboard `v`, checkbox click and the generation-checked ID action all send `Msg::ToggleChanges`. While comparing, the layer list is hidden and its origin action is inactive. The independent notes anchor leaves the layer cursor, focus and underlying page intact.

[The automation test](src/tests/accessibility.rs) paired each committed semantic generation with its own 96×28 screen. All four frames were at N=12 on `card/request`. The checkbox bounds were x=12, y=6, width 39, height 1.

| Generation | Input | checked | Focus | Screen excerpt |
| ---: | --- | --- | --- | --- |
| 16 | `i` | false | choices | `[ ] v  Changes since previous event` · `Applied layers` |
| 19 | `v` | true | notes | `[x] v` · `default → accept-edits` · `Added #12` |
| 21 | Toggle by ID | false | choices | `[ ] v` · `Applied layers` |
| 23 | Toggle by ID | true | notes | `[x] v` · `Event #11 → #12` · `Added #12` |

A request for generation 16 at generation 19 was rejected. After Esc the list regained focus and the toggle was unavailable. This is a test host with modal isolation and one visible focus owner. Desktop assistive technology remains untested.

## Evidence and visual review

I reviewed the gallery across sizes and themes. At 60 columns previews truncate, budget provenance continues below the fold and all three active cards fit. At 96 columns the adjacent detail gives the full request and distinguishes the highlighted row from the applied boundary. At 140 columns the Journal shows all 24 events, with substantial spare space on shorter pages. All 24 PNG files and the corresponding screen, cursor and cell JSON files were byte-identical to the same-host pre-change run. The 12 dark/light pairs had matching text. Four dark sample screens also matched native frame text after trimming right padding.

**Deliberate visual changes.** The modal gains a checkbox row, a scrollable changes view in place of the layer list, and a Help entry. The pointer improvement keeps a clicked row in place. An early light capture exposed a faint default label foreground (`#E2E8F0` on `#EBEFF2`) despite passing the driver's text checks. The label now explicitly uses the supplied palette. Final cells show `#162234` on `#EBEFF2` in light and `#E6EDF5` on `#1B2734` in dark. A click and cell regression checks both states in both themes. The fixed-size modal leaves spare room for long changes. In the backdrop the active tab loses contrast while the modal owns focus.

**Capture delivery remains open.** The six unedited review files were saved in local commit `6808d1a5` and a task archive with all 26 PNG files and both manifests was verified before the command service disconnected. I could not retrieve the binaries for GitHub after that failure. The [direct driver](../../docs/tui-lipan/tools/capture.py) produces the following files. These excerpts are from the captured viewports. Nothing was re-created or auto-approved.

| File in task archive | Visible evidence |
| --- | --- |
| `compare/comparison-60x18-dark.png` | `Recorded settings   12/24` · `[x] v` · `Event #11 → #12` · `Mode  default → accept-edits` · `Layers  Added #12` |
| `compare/comparison-96x28-light.png` | Same comparison, `12/24 Historical` and `3 active` above the modal. |
| `gallery/budget-96x28-dark.png` | `Merged  5` · `Applied  50000` · `host only` · `Earlier sources  ·  1` |
| `gallery/resolved-96x28-dark.png` | `24/24  Head` · `Entrance review complete` · `West gate confirmed` |
| `gallery/retry-96x28-dark.png` | `15/24  Historical` · `R3  Review A1 / Entrance B2` · `North gate` |
| `gallery/journal-96x28-dark.png` | `Highlight #15` · `Retry gate check` · `context.transition_committed` · `No client projection` |

### Original cases

| Cases | Result and evidence |
| --- | --- |
| C1, C2 | Pass. Budget 5 → 50000 with host-only explanation, effort profile, five earlier mode sources, per-key LSP authority and blocked checkout check. |
| C3, C4 | Pass. Quoted keys, conflicting diagnostic search and exact return, redaction, control escapes, Unicode cells and zero private matches. |
| H1, H2 | Pass. Inclusive read at 10/11, no future completion, recorded modes and layer counts through 14, unchanged checkout. |
| H3, H4 | Pass. Atomic R2/B1 ↔ R3/B2 between 14 and 15, edit at 19, summary and origin at 20. |
| H5, H6 | Pass. Distinct selection and N, filtered journal, bad jumps, unknown schema 99, damaged and empty bundles. |
| U1, U2 | Pass. Live reflow, modal focus, anchors and pointer isolation. Reordered and repeated-position replies are rejected when stale. |
| U3 | Pass on host. Unmodified driver, 24 + 2 frames, eight direct children exited zero without a signal. Additional PTY and tty checks below. |
| U4 | Pass. 10,000 events, 999 versus 1,000 active entries, search, paging, cross-link and return. |

The release [PTY checks](tools/pty_checks.py) passed the 24-step journey including multiline bracketed paste, tab and row clicks, SGR wheel, 60×18 → 38×9 → 140×42 recovery, plus Unicode, palette override and monochrome sessions. A supplemental live run repeated the #19 resize click, clicked the comparison at (9,3), toggled back by key to an identical dialog, checked 14 and 15, and followed the default layer to #2 at N=15. [The POSIX check](tools/tty_check.py) observed raw mode, exact attribute restoration, visible cursor and mouse, focus events, alternate screen and paste modes off after quit.

One supplemental Unicode PNG outside the requested tours remains unavailable. The 0.1.2 rasterizer returned exit 5 for U+0065 U+0301. The combining cell, wide characters and SVG checks passed. No normalization or replacement image was used.

## Measured change cost

Elapsed wall time uses the host clock. Setup and baseline took 5 min 33 s through 19:23:30 UTC. The fixes interval starts there and includes reproduction in the permanent tests. The feature interval starts at the fixes checkpoint and includes its isolated verification. Root checks ran concurrently. Counts are physical `git diff --numstat` lines after rustfmt. Production excludes the test-only host adapter. Packet preparation, reports, captures and recovery are excluded.

| Change and interval (UTC) | Production +/− | Tests +/− | Adapter +/− | Existing tests repaired | New tests |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fixes `3bb75768..bc49e28d`, 19:23:30–19:26:23 (2 min 53 s) | 35/20 | 66/0 | 0/0 | 0 | 3 |
| Feature `bc49e28d..296957b4`, 19:26:23–19:31:58 (5 min 35 s) | 147/17 | 265/3 | 15/2 | 0 | 7 |

- **Fixes.** `browser.rs` and `client.rs`, tests in `boundary.rs` and `interaction.rs`. New helper `Return::restore`. Existing reconstruction handles fallback. No new dependencies. Hardest diagnosis was the diagnostic return because the correct snapshot still drove the header while a second copy of page state silently replaced the list.
- **Feature.** `client.rs`, `dialog.rs`, `document.rs`, adapter `access.rs`, tests in `accessibility.rs`, `boundary.rs`, `components.rs` and `interaction.rs`. New helpers `recorded_changes`, `Dialog::notes_focused`, a local layer formatter, shared test evidence writer and a local semantic assertion. No new dependencies. The hardest failure was the light checkbox label. Its own widget style overrode the expected palette even though the text and checked state were correct.

Lipan supplied modal and scroll layout, checkbox semantics, callbacks, focus requests, TestBackend cells and AutomationSession snapshots. The client still owns historical identity, the virtual list window, focus policy, read generations and which actions apply to a layer. The shared unfiltered rows and explicit checkbox label style address two of those boundaries. A single window object for drawing, selection and semantic bounds would reduce the chance of another resize discrepancy. A reusable palette-aware control builder and a paired frame/semantic assertion for each theme would make the next dialog change easier. The local immutable lookup would need a generation-matched pair of reads for a remote reader. No integration or license decision is implied.

## Verification

From the repository root, the [assignment commands](../../docs/tui-lipan/ROUND-2.md) ran with a fresh target and fresh output directories. The probe script continued to create its own copy on each run. For repeat probes I set `CARGO_BUILD_BUILD_DIR` to the Inspector target to reuse compiled dependencies. Cargo rebuilt the staged Inspector each time.

| Isolated check | Observed |
| --- | --- |
| `python3 -B docs/tui-lipan/tools/check.py --stress "$run/load.json"` | Passed input checks and wrote 5,435,186 bytes. |
| `capture.py --plan` and `capture.py --comparison --plan` | 24 and 2 entries. |
| `cargo test --locked --release --manifest-path experiments/inspector/Cargo.toml` | Baseline 39 passed, 1 ignored. Fixes 42 passed, 1 ignored. |
| `python3 -B docs/tui-lipan/probe.py .` | Baseline 2/5, fixes 5/5, final 5/5. |
| Isolated `cargo fmt -- --check`, locked all-target Clippy with `-D warnings`, locked release build | Passed using the same manifest. |
| Final locked release tests with `INSPECTOR_LOAD`, fresh `INSPECTOR_EVIDENCE`, `--include-ignored --test-threads=1` | 50 passed, 0 failed, 0 ignored. Ten paired semantic records. |
| Supplied `capture.py` and `capture.py --comparison`, each with `--program`, fresh `--out` and NO_COLOR unset | Both passed with the direct child check, unchanged sequences and profile. |
| `tools/pty_checks.py` and `tools/tty_check.py` under the application | Passed with the same release binary. |

The timing case used 100 alternating jumps to 10 and 9999 at 96×28 after one warm-up. Median 0.843 ms, p95 1.385 ms, maximum 19.399 ms. These are headless dispatch-through-frame times on a shared machine during other builds.

### Repository checks and host limits

The sandbox could not reach the package proxy or start the tui-test daemon. Approved commands outside that sandbox and a writable task-local home for tui-test allowed the unmodified captures. The initial daemon start failed with exit 4 before any frame. All retries used fresh capture directories.

- `just review-issue 144` found no references in its advisory scan. Root working agreement and review checklist reviewed. The isolated trial has no separate crate checklist.
- `just coherence` passed 136 convention tests (2 ignored) and 21 workspace layout tests. `just coherence-base 61207a0e` passed, including zero new cross-crate copies.
- `just coherence-base origin/main` at `00e0a023` passed conventions and comparison fixtures. Its `just dupes` step found one 76-token match relative to main between `verona-core/src/scheduler/spill_reader.rs` and `verona-tools-fs/src/image.rs`. The `crates` tree object is identical at the parent, starting revision and feature checkpoint (`551f1a4f`). That inherited difference is outside this assignment.
- **Root `just ci` and `just lint` remain unconfirmed.** First attempts hit local socket restrictions in catalog and telemetry mocks. Retrying with socket access passed those tests. Removing the host's error-only `RUST_LOG` restored CLI warning checks. Running both recipes with one root build directory then let the lint profile checks change the CLI during the test run. Six disclosure assertions failed. I restarted CI once the ordinary dev binary was restored and lint had moved to release. At last observation root formatting, Clippy, hygiene and logging tests had passed. Workspace tests and optimized logging profiles were still running when the Cloud command service disconnected with HTTP 502. I could not confirm their final statuses or completion of root documentation checks.

### Delivery recovery

The command connection stayed unavailable before Git push. I used GitHub's Git data API with the original parent and the recorded edits. The fixes and feature are separate commits. I checked the per-file additions and deletions against the local counts. Using the resulting trees with the original local commit metadata reproduced the full fixes ID `f5e2e06692400308d1c7e6d7705f56b81682696c` and the recorded feature ID prefix `1722a16e`. The published commit IDs differ because the GitHub commits have new metadata. The isolated test results above are from the original local run.
