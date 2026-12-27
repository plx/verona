# Ratatui Inspector · round two

Part of [#144](https://github.com/plx/verona/issues/144) · [Draft #1631](https://github.com/plx/verona/pull/1631) · [Assignment](../../docs/ratatui/ROUND-2.md) · [Contract](../../docs/ratatui/CONTRACT.md)

**Three of five probes passed at the start. All five passed after the fixes and again after the feature.** The two failures exposed a timing-dependent origin and a row that moved after a correct click. The full Inspector run passed 47 tests. Both new PTY captures show the permission change and the added layer. All 24 original gallery frames matched the starting revision byte for byte.

To try the change, open Resolved with `2`, type `g12`, press Enter, then `i` and `v`. The dialog compares #11 with #12. Press `v` again for the original values or Esc to return to the same entry.

[Compare · 60×18 dark](review-round-2/comparison-60x18-dark.png) · [Compare · 96×28 light](review-round-2/comparison-96x28-light.png) · [All six captures](#visual-review-and-terminal-evidence)

## Starting point

| Item | Recorded value |
| --- | --- |
| Checkout | Fetched from origin and switched to a clean local tracking branch for `eval/ratatui-round-2` at `f7116627008c7cb1cdaebe5bc4fd4565cc9c237b` before edits. The direct parent is `plx/szpt8` at `8bc81d47a2da4fc8f0826642aff403bdbd5cec2c` ([#1601](https://github.com/plx/verona/pull/1601)). |
| Start | 2026-12-27 19:18:24 UTC on the checkout host. First baseline commands at 19:18:37. |
| Host | `6313a30e53c1`, Debian 13.7, Linux 6.18.64 x86_64, four-CPU quota, 16 GiB memory limit. |
| Toolchain | rustc 1.100.1 (`20ddd0171`), Cargo 1.100.1, LLVM 23.1.5, Python 3.12.14. Inspector locks Ratatui 0.30.2 and Crossterm 0.29.0. |
| Scope | One independent run using the packet, application and [first report](EVALUATION.md) in this checkout. Only the isolated Inspector changed. The packet, parent, first report, engine, workspace files, lockfiles and CI are unchanged. |

## Regression results

The packet validator passed and generated the 10,000-event fixture. The two plans listed 24 original frames and two comparison frames. The initial locked release suite passed 35 tests with two opt-in stress tests ignored. The unchanged [probe runner](../../docs/ratatui/probe.py) appended the [five tests](../../docs/ratatui/probe.rs.inc) to a disposable copy. Two runs before editing produced the same three passes and two assertion failures. No probe setup or assertion needed changing.

| Probe | At `f7116627` | At `92749d1b` | Final | Observation |
| --- | --- | --- | --- | --- |
| Diagnostic return | Pass | Pass | Pass | With #15 held, D1 focused `detail/key/typo`. Delivery during Settings survived Back. Resolved showed 15/24, R3, Entrance B2, North gate and three active cards. |
| Recorded timing | Fail | Pass | Pass | Both paths showed `plan` at 15/24. Now both focus `layer/14` and follow it to `event/14` with N still 15. |
| Filter predecessor | Pass | Pass | Pass | Filter the completed read at #11 by `North gate`, step back to #10 and see `No matches`. Esc selects `card/plan` (“Check both entrances”). The saved order retains the predecessor. |
| Resize and click | Fail on position only | Pass | Pass | Home, End at 140×42, then 60×18. The click selected #19 with N = 24 throughout. Its row now stays at y = 4. |
| Semantic row | Pass | Pass | Pass | At 60×18, filtering by `config.applied` put “Refresh defaults again” at 4/4. The painted row and `event/14` bounds agreed. Clicking kept N = 24. Enter and separate activation by ID both applied #14. |

### First failures and fixes

**Recorded timing** failed at `checks/interaction.rs:931:5` in the staged copy, on “opening before vs after reply”. The tuples are dialog focus and the Journal selection after `o`.

```text
 left: ("text/Recorded", "event/2")
right: ("layer/14", "event/14")
```

The early dialog had zero available layers during loading. It kept text focus and the first index after the data arrived. The late dialog selected the newest layer. [Delivery](src/app.rs) now initializes a still-open Recorded dialog through the normal opening path once the request serial and position match. A dismissed dialog stays closed. The regression is `pending_recorded_dialog_follows_the_latest_layer_on_delivery`.

**Resize and click** failed at `checks/interaction.rs:964:5`, on “click shifted the row”, with `left: Some(14)` and `right: Some(4)`. The relevant zero-based screen rows were

```text
before   Browsing #24   Pinned #24   window #19–24   y=4    #19 Updated the note
after    Browsing #19   Pinned #24   window #14–19   y=14   #19 Updated the note
```

This was the proposed usability improvement. Drawing revealed a copy of the cursor for the smaller capacity. Selecting a row recomputed the window from the old large-screen anchor. The shared [row action](src/app/input.rs) now commits the painted window before selecting within it. A resize alone still preserves the original anchor. The regression is `resized_journal_keeps_clicked_row_in_place`. A separate live mouse run kept “Updated the note” at (11, 4) before and after the click.

Both [permanent regressions](checks/interaction.rs) failed against the old application first. At the fix checkpoint the original suite plus both regressions passed 37 tests with two ignored, and the standalone probes passed 5/5.

## Recorded settings comparison

The footer and Help advertise `v`. The keyboard, pointer and semantic button all use `toggle_comparison`. The comparison takes the pinned position even when the Journal highlight is elsewhere. It saves the values focus and text anchor and keeps the selected layer. The changes pane owns scrolling and has no hidden layer actions. Toggling back restores the bookmark. Esc dismisses either state and preserves the underlying filter, scroll, selection and focus.

| Event | Result |
| --- | --- |
| #12 | `#11 → #12`, `Mode  default → accept-edits`, `Layers  Added #12` |
| #14 | `#13 → #14`, only `Layers  Added #14`. Mode remains `plan`. |
| #15 | `#14 → #15`, `No recorded settings changed.` The scope transition to B2 is outside the comparison. |
| #1 | `No previous event.` The guard runs before subtraction or lookup. No request for zero. |
| #2 | Role and mode go from `not recorded yet` to `main` and `default`, with layer #2 added. |
| Damaged history | `History unavailable at #26.` and `History unavailable at #25.` Returning to #24 shows the empty result. A separate fixture checks a readable current event with an unreadable predecessor. |

[App::comparison](src/app.rs) waits for the existing accepted read of N. While waiting the document says `Reading history…`. The previous event is resolved in the same immutable session by its event number. Sparse snapshots may cover both positions. A delayed #12, #14, #12 test rejects the earlier #12 by serial and the late #14, keeps the comparison open on delivery and restores the correct layer on return.

[Document composition](src/ui/document.rs) compares role, mode, explicit model override and ordered layer references. It omits equal fields, marks absent scalars explicitly, reports appended or removed layers and prints both lists for replacements or reordering. The [component test](checks/components.rs) exercises a missing role, removal of an override, reorder and removal of layers, including cell color. [Contract tests](checks/contract.rs) cover sparse history and independent scroll anchors at 60×18. [Whole-client tests](checks/interaction.rs) exercise real key events on scrolled Resolved detail and a filtered Journal browsing #14 while pinned at #12.

### Same-frame evidence

The [adapter test](checks/accessibility.rs) saves the screen and semantic tree from each draw. These excerpts are from a 96×28 TestBackend run on Resolved. Both frames have N = 12, head = 24, selection `card/request` and modal `dialog/Recorded`. The enabled button has ID `compare`, name “Compare with preceding event” and action `Activate`.

| Frame / generation | Pressed | Focus | Button bounds (x, y, w, h) | Document and footer |
| --- | --- | --- | --- | --- |
| 6 / 15 | false | `layer/12` | 11, 21, 11, 1 | Session values · `v Changes` |
| 7 / 17 | true | `text/Recorded` | 11, 16, 11, 1 | Changes · `v Values` |

```text
Session values                   ▸ Changes   #11 → #12
  Role        main                 Mode        default → accept-edits
  Mode        accept-edits         Layers      Added #12
  Override    not recorded yet
▸ Applied layers    3 / 3
```

The columns above excerpt separate frames. The pressed document description contains exactly `Mode  default → accept-edits` and `Layers  Added #12` on successive lines. Reusing the old generation fails. Clicking the visible toggle restores `layer/12`. Pressing `v` reproduces the compared screen. The 96×28 light PTY text matched all 28 rows of the compared headless frame after trimming trailing padding.

## Cost of the two changes

Wall time uses the host clock from the first completed probe run to the fix commit, then to the feature commit. These intervals include diagnosis, writing tests and the corresponding reruns. Some builds ran concurrently. The first probe run finished 1m09s after the start. The fixes interval includes the confirming rerun. Final evidence checks, root checks and reporting are outside the two intervals.

| Stage and UTC interval | Production +/− | Tests +/− | Adapter +/− | Existing tests repaired | Dependencies added |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fixes · 19:19:33–19:21:57 · 2m24s | 12/2 | 34/0 | 0/0 | 0 | 0 |
| Feature · 19:21:57–19:28:26 · 6m29s | 171/31 | 244/1 | 4/0 | 0 | 0 |

Physical additions and deletions come from `git diff --numstat f7116627 92749d1b` and `git diff --numstat 92749d1b b03b832d`. Each file counts once. The packet, report and evidence are excluded.

- **Fixes.** `src/app.rs` +5/0 and `src/app/input.rs` +7/2. Two tests in `checks/interaction.rs` +34/0. No new helpers. The hardest part was isolating a window shift even though hit testing, selected ID and pinned position were already correct. Comparing the painted y coordinate with the visible bounds before and after the click exposed it.
- **Feature.** Under `src/`, `app.rs` +72/18, `app/input.rs` +6/4, `ui/dialog.rs` +55/8, `ui/document.rs` +38/1 and adapter `semantic.rs` +4/0. Eight new Rust tests under `checks/` in `accessibility.rs` +46/0, `components.rs` +26/0, `contract.rs` +43/0 and `interaction.rs` +122/0. Extended the existing PTY journey in `terminal.py` +7/1. A new scroll test initially assumed a phrase fit one line. The 60-column render wrapped it, so the synthetic marker became one word, `override-end`, keeping the scroll and restoration checks.
- **New helpers.** `Comparison`, `App::comparison`, `Modal::comparing`, `App::toggle_comparison` and `document::changes` with a local reference formatter. The adapter adds `Target::Compare` and an optional pressed state. The hardest feature case was a reply arriving with Changes already open. Reinitializing the modal alone loses the active comparison. Keeping the loading bookmark alone restores an invalid default layer. On accepted delivery the app initializes the values state and reapplies the toggle. This preserves both the live pane and its return target.

Ratatui supplied frame geometry, styled lines, block borders, overlay clearing, the cell buffer and TestBackend. Crossterm supplied key, paste, mouse and resize events. Inspector owns the selection window, bookmarks, hit regions, reflow, reply validation, field comparison and semantic publication. The semantic tree is an in-process adapter. This run did not test an OS screen reader. Using the existing document renderer kept layout and semantic text together. Committing a projected cursor on click and rebuilding the loading dialog on delivery both require application code. For a similar change I would share one visible-window calculation between painting and selection, and give the dialog one routine for refreshing its bookmark from a settled reply.

## Visual review and terminal evidence

I reviewed the 24 gallery images and the 60×18 dark and 96×28 light comparisons. The narrow gallery preserves the host-only warning, active selection and Journal pin while shortening previews. The wider layouts show provenance and event detail side by side with the list. Both comparison images show 12/24, the full `default → accept-edits` direction, the added reference and the return key. The surrounding page is visible around the smaller dialog.

**Deliberate visual changes.** Recorded settings has a `v Changes` button and tighter footer spacing. The compact scrollable changes pane highlights `v Values` and replaces the layer list. Help describes the shortcut. On delayed delivery the newest layer gains focus. Clicking a resized Journal row leaves it under the pointer. The original gallery never opens these dialogs or performs that click.

**Checks on the captures.** I built a separate release from an archive of `f7116627` and ran the same unmodified driver and profile on this host. All 24 original PNG files and all 24 corresponding frame JSON files were byte-identical across releases. The gallery verifier checked 77,184 cells, 12 dark/light text pairs, the four semantic screen matches, hashes, hidden cursors and absence of links. The two comparison frames added 3,768 checked cells with hidden cursors and no links. The task attachment interface links PRs and worktrees. The six requested synthetic images are in a separate [evidence commit](https://github.com/plx/verona/commit/dc906b3035fe0e45f4c3cfa4b23af5cb89818441). Each file matches its original capture byte for byte. Visual selection remains with the independent reviewer.

| Direct capture | Observation |
| --- | --- |
| [Changes · 60×18 dark](review-round-2/comparison-60x18-dark.png) | Both changed fields, positions and return key fit. |
| [Changes · 96×28 light](review-round-2/comparison-96x28-light.png) | The comparison stays centered over the historical Resolved view. |
| [Budget · 96×28 dark](review-round-2/budget-96x28-dark.png) | The project supplied 5. Host authority applied 50000. |
| [Resolved · 96×28 dark](review-round-2/resolved-96x28-dark.png) | At 24/24 the request, summary and final answer remain. |
| [Retry · 96×28 dark](review-round-2/retry-96x28-dark.png) | At 15/24 R3 and Entrance B2 appear with North gate. |
| [Journal · 96×28 dark](review-round-2/journal-96x28-dark.png) | The retry at #15 is highlighted and pinned. |

**Capture setup.** Microsoft tui-test 0.1.2 on Linux x86_64, Alacritty 0.26.0, portable-pty 0.9.0, JetBrains Mono Regular 2.304 and the supplied [profile](../../docs/ratatui/inputs/tui-test.toml). The driver launched the binary directly and checked exit code zero and no signal for every session. The older exit adapter was only exercised separately by the terminal harness on its controls. The first round's exit-check limitation did not recur. Both final manifests identify the same release SHA-256, `801cbd9188dd974b7f9a78a1daebed31a532a58adb7d95be644826a27fd2e4ff`.

## Reproduction and isolated results

Run at the repository root with assertions enabled, the pinned toolchain, the CLI and font above on the host, and a fresh directory per run. The five checks through the first `probe.py` invocation also ran before any source edits. The initial probe command returns nonzero at the starting revision.

```sh
kit=docs/ratatui
app=experiments/inspector
manifest="$app/Cargo.toml"
run=$(mktemp -d)
export CARGO_TARGET_DIR="$run/target" RUSTUP_TOOLCHAIN=1.100.1
python3 -B "$kit/tools/check.py" --stress "$run/load.json"
python3 -B "$kit/tools/capture.py" --plan
python3 -B "$kit/tools/capture.py" --comparison --plan
cargo test --locked --release --manifest-path "$manifest"
python3 -B "$kit/probe.py" .

cargo fmt --manifest-path "$manifest" -- --check
cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
cargo build --locked --release --manifest-path "$manifest"
mkdir "$run/final"
INSPECTOR_STRESS="$run/load.json" INSPECTOR_EVIDENCE="$run/final" \
  cargo test --locked --release --manifest-path "$manifest" -- --include-ignored --test-threads=1
python3 -B "$kit/probe.py" .
program="$CARGO_TARGET_DIR/release/inspector"
env -u NO_COLOR python3 -B "$kit/tools/capture.py" --program "$program" --out "$run/gallery"
env -u NO_COLOR python3 -B "$kit/tools/capture.py" --comparison --program "$program" --out "$run/compare"
env -u NO_COLOR python3 -B "$app/checks/terminal.py" --cli tui-test --program "$program" --out "$run/terminal"
python3 -B "$app/checks/measure.py" --out "$run/measure"
ln -s "$run/final" "$run/semantic"
ln -s "$run/final/timings.json" "$run/timings.json"
python3 -B "$app/checks/verify.py" --program "$program" --evidence "$run"
```

| Check | Final observation |
| --- | --- |
| Formatting, Clippy, release build | All passed with the isolated manifest and target. |
| Release tests | 45 regular passes and two ignored by default. With stress and evidence enabled, 47 passed, zero failed or ignored in 1.45s. Includes C1–C4, H1–H6, U1, U2, U4, component, semantic and generated tests. The five probes ran separately and passed. |
| Clean rebuild | In a fresh directory I unpacked the app, packet and toolchain from the local feature commit with `git archive` and repeated the locked release build and all tests with `--offline`. All 47 passed again. The executable and both saved comparison states (screen text plus trees) were byte-identical to the first run. |
| Generated journeys | 32 seeds (14400–14431) × 128 operations, 5,707 events. All passed. |
| Executable (U3) | Direct PTY tour passed live resize including 38×9 and restoration, pointer and wheel, modal isolation, bracketed multiline paste, Unicode and escapes, comparison and return, dismissal, themes, damaged and empty bundles, cursor, terminal modes, termios restoration and clean exit. Additional live runs exercised the resized #19 click, pointer toggling at #14, #15 and #1, and #26 → #25 → #24 recovery. |
| Evidence and sensitivity | `verify.py` passed. In a disposable copy, `measure.py` caught each seeded focus, overlay and history fault at the intended assertion (exit 101), then passed after each restoration. Five warm runs passed all 140 interaction test executions. |
| Local timings | 10,000 events, 5,435,186 bytes, 96×28 TestBackend. Load 116.84 ms, setup plus first frame 1.03 ms. Over 100 alternating jumps to #10 and #9999, median/p95/max were 668/857/1,268 µs for the full jump and 152/197/239 µs for Enter alone. Offline dev build 27.22 s clean, median 0.054 s warm, 0.607 s after a label edit. Concurrent root builds make these observations host-specific. |

**Environment.** The sandbox could not reach the Git and crates.io proxies. The first Cargo attempt exited 101 fetching Crossterm before compiling. The first baseline capture exited 4 when the tui-test daemon could not accept socket connections. Rerunning with network and local socket access resolved both. The disposable measurement copy initially lacked a rustup default outside the checkout. Explicitly exporting the pinned toolchain fixed that run in a fresh directory. None of these were probe assertions.

## Verona workspace checks

These use the root target separately from Inspector. `just coherence` passed (136 plus 21 tests, two ignored). `just coherence-base 8bc81d47` and `just dupes 8bc81d47` passed against the frozen parent with ten existing matches and zero additions.

The `cargo test --workspace` stage passed 5,075 tests with 52 ignored across 207 test summaries, including doctests. The separate logging stage passed 235 tests. These counts exclude Inspector. Root Clippy passed its fixtures and emitted existing partial-feature warnings for eight unreachable `reqwest::blocking` entries in the root Clippy configuration. Inspector Clippy was clean with warnings denied.

For the root checks I unset `CARGO_TARGET_DIR`, set `CARGO_BUILD_JOBS=3` and disabled dev and test debug symbols to conserve disk space. The first CI run could not bind loopback ports for eight catalog tests. After enabling local sockets, the workspace's ancestor `.git` marker affected project discovery for 12 CLI diagnostics tests. All 52 passed with a fresh private `TMPDIR` under `/var/tmp`. The host also set `RUST_LOG` to errors only for Verona. That suppressed warnings expected in 24 CLI run tests and five logging checks. A single failing test passed with the filter unset. With that change the full CLI run suite passed 362 tests with 18 ignored. No test expectations or root files changed.

**Open baseline difference.** With `origin/main` fetched at `00e0a023`, `just coherence-base origin/main` passed the conventions comparison and fixtures, then failed the duplicate check. `just dupes origin/main` also reported four new matches relative to main. Three pair `verona-context/src/archive.rs` with LSP symbols and filesystem grep and read. One pairs the core spill reader with filesystem image handling. `git diff --quiet 8bc81d47 -- crates` succeeded. All four matches are inherited on this stack. No engine edits or suppressions were made.

**Hosted checks.** On the [published code and report at `e1c3436b`](https://github.com/plx/verona/actions/runs/52166067492), 17 of 18 CI jobs passed. This includes Ubuntu and macOS tests, docs, logging profiles, Clippy, hk, and duplicate detection on the actual PR base. Parser fuzzing also passed. The [root dependency audit](https://github.com/plx/verona/actions/runs/52166067492/job/161309940931) failed on `RUSTSEC-2026-0724`. This stack leaves the affected root dependency set and its policy unchanged. The only subsequent changes are this report and the six images.

## Recovery and verification

The original cloud host disconnected during the root distribution build (HTTP 502). All Inspector tests, captures and the clean offline rebuild had finished. I used the recorded changes and the exact starting revision to publish the fixes and feature separately through GitHub. The local checkpoints were `8c846463` and `bddb2b7d`. The published checkpoints are [`92749d1b`](https://github.com/plx/verona/commit/92749d1b6407d31fd7d24dc608e1d2596419afe4) and [`b03b832d`](https://github.com/plx/verona/commit/b03b832dec70376bb26e963cb7e938824d422b29).

The workspace reconnected on `4e852dd8dbf4`. The intermediate fix commit differs by one equivalent dialog guard. Rustfmt requested a line wrap there. The feature replaces that guard and the complete feature trees are identical (`git diff --exit-code bddb2b7d b03b832d`). The 25-file source manifest including tests, Cargo manifest and lock matched the release run with SHA-256 `caa701f63a8bce95a10a1adf9972ca884cdcba5d1dbe38b6993f6d0959aae026` using [measure.py](checks/measure.py)'s `code.json` format. I recovered the original images from local commit `777dedc0` without recapturing them.

On the recovered host I ran the published fix checkpoint from a fresh archive. It passed 37 tests with two ignored and all five standalone probes. The final checkout passed formatting, Clippy, all 47 tests and the five probes. The semantic records and verifier output were byte-identical to the first run. The frozen-parent coherence comparison passed again.

A second terminal disconnect interrupted the local root reruns. I cannot confirm final local exit codes for `just ci` and `just lint`. The hosted results above cover the distribution and documentation stages. I retained the six original captures, checked their SHA-256 digests against the local files, and sent them through GitHub in their own commit. The remote draft is the delivery record. Local recovery commits have different IDs. The final selection remains with the independent reviewer.
