# Verona Inspector · Lipan implementation report

**tui-lipan 0.62.0** · [Verona #144](https://github.com/plx/verona/issues/144) · 26 December 2026

The offline Inspector covers all three views, diagnostics, recorded settings and links in both directions. **13 acceptance cases passed. U3 is partial.** All 24 frames were captured, with an adjustment to the shared driver's final exit assertion. The unmodified driver failed after capturing its four sample scenes. The comparison still needs an agreed exit check.

| Baseline | Value |
| --- | --- |
| Verona base at measurement | `857ccc42f265a7386cb613b97c9bacc935a6a0dd` on `plx/jdce5`. The brief names `e95992b0c009c99a6385eef7c82eff05896aeba3` as its design reference. |
| [Frozen source](../../.context/lipan/evidence/source.tar) | SHA-256 `be810447909232df73c899224bb0b560761042f8efdb427c009590e8c2f11dc0`. The 23 files include both Cargo files, Rust source, tests and local tools. The report and supplied packet are separate. |
| [Host](../../.context/lipan/evidence/host/platform.txt) | Apple M4 Max, 16 logical CPUs, 64 GiB, macOS 27.2.1 build 26B131, `aarch64-apple-darwin`. Rust 1.100.1, Cargo 1.100.1, Python 3.15.0. |
| Effort | About 59 minutes including verification and report. One implementing agent. No parallel help or inspection of another candidate. |
| Scope | Synthetic input only. No Verona crate dependencies, product edits, external services in the client, user configuration discovery, live session actions, upstream patches or maintenance round. |

**Local review files.** The evidence lives in `.context/lipan/evidence/` under the checkout root. The exercise packet and generated evidence are excluded from the PR, so links to those files resolve only in the prepared evaluation worktree. Keep the packet's [12 files](../../.context/lipan/evidence/host/packet.json) in `docs/tui-lipan/`. The tests compile the small supplied examples into the test binary. The runnable client always opens explicit paths.

**[Open the 24-frame gallery](../../.context/lipan/evidence/gallery/gallery.md)** · [Manifest](../../.context/lipan/evidence/gallery/manifest.json)

| Scene | What to look for |
| --- | --- |
| [Budget · 96×28 dark](../../.context/lipan/evidence/gallery/budget-96x28-dark.png) | Project value 5, host value 50000, the earlier user source and diagnostic D2 together. |
| [Resolved · 60×18 light](../../.context/lipan/evidence/gallery/resolved-60x18-light.png) | All three active cards fit in one column at head. Enter opens the full body. |
| [Retry · 140×42 dark](../../.context/lipan/evidence/gallery/retry-140x42-dark.png) | At #15 the read still says north. The open attempt is B2, the mode is plan and four layers are recorded. |
| [Journal · 96×28 light](../../.context/lipan/evidence/gallery/journal-96x28-light.png) | The committed retry has no client projection. The diamond marks N independently of the selection chevron. |

I inspected all 24 unedited viewports. At 60 columns long previews truncate and the key's earlier sources require scrolling. At 96 columns the selected card and full body can be read together. At 140 columns the journal fits all 24 events, and the budget search leaves considerable empty space. The 12 paired dark/light screens have identical text. These are review candidates. Require an independent visual review before adopting or replacing a baseline.

## How to reproduce

Start at the checkout root. Use the supplied [run guide](../../docs/tui-lipan/RUN.md), Python 3.11+ and the [Microsoft tui-test 0.1.2 release](https://github.com/microsoft/tui-test/releases/tag/0.1.2). The local CLI is already present. The arm64 macOS release archive `tui-test-aarch64-apple-darwin.tar.gz` had SHA-256 `0b73383a047d5947fc8280b696b0561fb90625d67d89bc2b89c70007f5af9b52`. Its [binary hash and backends](../../.context/lipan/evidence/host/platform.txt) identify the exact build. A cold machine needs the Rust dependencies, CLI, fonts and packet. Offline runs work once those are available. The CLI needs permission to create its local session and PTY.

```sh
kit="$PWD/docs/tui-lipan"
code="$PWD/experiments/inspector"
cli="$PWD/.context/lipan/tools/tui-test"
mkdir -p "$PWD/.context/lipan"
run="$(mktemp -d "$PWD/.context/lipan/review-XXXXXX")"
export CARGO_TARGET_DIR="$run/target"
program="$CARGO_TARGET_DIR/release/inspector"
export LANG=en_US.UTF-8 LC_ALL=C.UTF-8
unset NO_COLOR TUI_TEST_RECORDING_FONT_FAMILIES
"$cli" --version
(cd "$kit" && python3 -B tools/check.py --stress "$run/load.json" && python3 -B tools/capture.py --plan)
(cd "$code" && cargo fetch --locked --offline)
(cd "$code" && cargo build --release --offline --locked)
"$program" --data "$kit/inputs/gate.json" --themes "$kit/inputs/themes.json" --theme dark
```

For a first fetch on an uncached machine omit `--offline` from `cargo fetch`. To run the archived code, extract `source.tar` at the root of a clean Verona checkout with this packet in the same location. The [independent rebuild](../../.context/lipan/evidence/reproduced.log) used a fresh target, a byte-identical source extraction and the original packet. The root `clippy.toml` still applies. The rebuilt and original release executables share SHA-256 `d21ae443ebfb159badd56cc1b292033692fead48b77e14f873e88945c34b2000`.

The existing executable is `.context/lipan/target/release/inspector` in this worktree. For a quick launch from the root, run the following.

```sh
env -u NO_COLOR .context/lipan/target/release/inspector \
  --data docs/tui-lipan/inputs/gate.json --themes docs/tui-lipan/inputs/themes.json --theme dark
```

**Keyboard tour.** Start with `/budgets.session.tokens` and Enter twice. Esc then `2` shows head. Type `g10` and Enter, then `]` for the read result. Press `i`, close it with Esc, step once more and reopen it for the layer added at #12. Jump to #15, press `3` and Space to inspect the retry. Move the cursor after Esc to see the highlight separate from N. Enter applies the row. From a card detail press `o` for its latest source or use the left arrow first for an earlier source. Esc returns. Use `1`, `s` and `d` for sections and diagnostics, `?` for help, `t` for theme and `q` to quit with no open layer.

```sh
(cd "$code" && cargo fmt --all -- --check)
(cd "$code" && cargo clippy --offline --locked --all-targets -- -D warnings)
(cd "$code" && cargo test --offline --locked tests::interaction::)
(cd "$code" && INSPECTOR_EVIDENCE="$run" cargo test --offline --locked)
(cd "$code" && INSPECTOR_SEED=7 cargo test --offline --locked stateful_walks -- --nocapture)
(cd "$code" && INSPECTOR_LOAD="$run/load.json" cargo test --offline --locked u4_full_workload)
(cd "$code" && INSPECTOR_LOAD="$run/load.json" INSPECTOR_EVIDENCE="$run" \
  cargo test --offline --locked --release navigation_latency -- --ignored --nocapture --test-threads=1)
python3 -B "$code/tools/measure.py" --out "$run/builds" --target "$run/measure-target"
python3 -B "$code/tools/pty_checks.py" --packet "$kit" --cli "$cli" --program "$program" --out "$run/pty"
python3 -B "$code/tools/tty_check.py" --program "$program" --out "$run/tty.json"
```

The full suite invokes the supplied stress generator in memory if `INSPECTOR_LOAD` is unset. The explicit timing run is the only ignored test. `measure.py` creates a disposable copy, uses its own target, checks each fault diagnostic and verifies source hashes after restoration.

### Capture and exit discrepancy

Reproduce the [unmodified sample](../../.context/lipan/evidence/original.log) separately. Expect the last assertion to fail on this build.

```sh
python3 -B "$kit/tools/capture.py" --cli "$cli" --program "$program" \
  --out "$run/original" --size 96x28 --theme dark
```

The [packet](../../docs/tui-lipan/tools/capture.py) calls `run` directly. Its `wait exit` succeeded. The following `expect exit-code 0` returned 1, with no tracked shell command. The CLI's [help](../../.context/lipan/evidence/host/exit-check.txt) distinguishes the foreground command from the session program. After quitting, [state](../../.context/lipan/evidence/pty/journey/exit.json) reported `exited = 0`, `exit_signal = null` and `last_exit = null`. The four PNG images and their cell/cursor JSON files were byte-identical across the original run and the adjusted run.

```sh
python3 -B "$code/tools/capture_direct.py" "$kit" --cli "$cli" --program "$program" \
  --out "$run/gallery"
```

[Local adapter](tools/capture_direct.py) imports the unmodified driver and intercepts only that exact final assertion. It requires a clean direct-child exit via `--json state` after the existing wait. Same ordered steps, landmarks, stability checks, backend, palettes, dimensions, capture code and fresh sessions. Six sessions exited 0. The manifest is the kit's own, so read it with this disclosure. **The original complete run is blocked.** Agree on a common exit check and rerun before comparative scoring. This report covers one arm only.

I used Alacritty 0.26.0 and portable-pty 0.9.0, `TERM=xterm-256color`, `COLORTERM=truecolor`, `LANG=en_US.UTF-8` and `LC_ALL=C.UTF-8`. The shell here set `NO_COLOR=1`. Unsetting it for both palettes is essential. [Render profile](../../docs/tui-lipan/inputs/tui-test.toml) uses JetBrains Mono, size 16, eight pixels of content padding and no title bar. No font override was set. The pinned renderer loads bundled and system faces, with an ordered [fallback catalog](https://github.com/microsoft/tui-test/blob/0.1.2/crates/tui-test/src/render/font.rs#L310-L360) including Menlo, DejaVu Sans Mono, PingFang SC and Apple Color Emoji. [Host probes](../../.context/lipan/evidence/host/fonts.json) record file hashes and fontconfig matches. The CLI does not identify the face used for each rasterized glyph.

## Coverage and evidence

[Test log](../../.context/lipan/evidence/test.log) · [Format](../../.context/lipan/evidence/format.log) · [Clippy](../../.context/lipan/evidence/clippy.log) · [Release](../../.context/lipan/evidence/release.log). Test names below refer to [interaction](src/tests/interaction.rs) unless linked to another module.

| ID | Status | Test and observed behavior | Limitation |
| --- | --- | --- | --- |
| C1 | Pass | `c1_checkout_provenance` searches the full key, then Enter. Project 5 loses to user 50000. The host-only explanation and earlier user source are visible. | Narrow detail scrolls. |
| C2 | Pass | `c2_key_authority` opens four keys. Personal profile careful gives high. Mode shows flags and five prior sources. LSP changes true to false despite the section hint. The checkout check is disallowed. | Supplied application decisions only. No commands execute. |
| C3 | Pass | `c3_diagnostic_return` and `section_jump_and_preserved_places` exercise mixed case, quoted `audit.east`, zero matches, D1 to `permissions.denny` under a filter, then Esc back to the same row, top and query. | Diagnostic links close their picker. |
| C4 | Pass | `c4_private_and_controls`, [component cells](src/tests/components.rs) and [real glyphs](../../.context/lipan/evidence/pty/unicode/glyphs.json) show redaction, escaped ESC and direction override, intact accents and wide characters. Searching the private prefix in all three views yields zero. | Extra combining-mark PNG blocked. [Supplemental SVG](../../.context/lipan/evidence/pty/unicode/controls.svg) and cells preserved. |
| H1 | Pass | `h1_inclusive` starts at 24 with request, summary and final. `g10` shows the running read and no future search hit. `]` produces the result at 11. [Semantic check](src/tests/accessibility.rs) also excludes future names and bodies. | The session title appears only at head. |
| H2 | Pass | `h2_recorded_only` opens `i` at 11–14. Identical three cards, modes default → accept-edits → plan → plan, layer counts 2 → 3 → 3 → 4. The #12 link has no client projection. Checkout retains careful and untrusted. | Early fields stay unrecorded. A [variant](src/tests/data.rs) exercises a supplied override. |
| H3 | Pass | `h3_atomic_transition` goes 14 → 15 → 14 and inspects #15 with Space. Review A1 persists. R2/B1 changes to R3/B2 and back. The internal envelope explains the retry. | In-flight reads clear old state. |
| H4 | Pass | `h4_fold_and_origin` sees the edit at 19, then only request and summary with no open scopes at 20. Selection falls back to the surviving request. Summary origin opens #20. The edit still matches in Journal. Head retains the summary selection. | Card identity comes from the bundle. |
| H5 | Pass | `h5_distinct_cursor` finds only 2, 3, 12 and 14. Space keeps N at 24. Enter pins 12. `]` clears the hiding filter and visits 13. Zero, overflow, sign, letters, blank and past-head input retain N. | Search is a literal, lowercase substring match. |
| H6 | Pass | `h6_read_gap` and `gap_replaces_recorded_settings` go 26 → 25 → 24 → head. State and recorded settings are unavailable across the gap, schema 99 remains browsable, 24 recovers and 26 drops the old data. Empty input retains 20 sections and shows no session. | [Unknown payload test](src/tests/data.rs) also uses structured data under version 99. |
| U1 | Pass | `u1_live_resize`, `anchor_survives_reflow_search_and_link`, `help_isolates_background`, `pointer_region_and_clipping` and `focus_marker_follows_tab` cover both directions through the grids, a nonzero scroll anchor, covered controls and theme changes. | Compact mode hides the second pane. |
| U2 | Pass | [`u2_out_of_order`](src/tests/boundary.rs) queues 11 then 15, delivers 15 while `i` is open, then 11. The screen, layer list, R3, B2, plan and journal highlight remain at 15. Another test revisits 11 and rejects the original generation. | Deterministic controlled delivery. The offline reader answers locally. |
| U3 | Partial | `native_tour`, [adjusted gallery](../../.context/lipan/evidence/gallery/gallery.md), [PTY steps](../../.context/lipan/evidence/pty/journey/steps.json) and [tty check](../../.context/lipan/evidence/tty.json) cover all landmarks, paste, mouse, resize, narrow recovery and clean exits. | Original driver exits with an error after its first four frames. |
| U4 | Pass | [`u4_full_workload`](src/tests/load.rs) and [run](../../.context/lipan/evidence/stress.log) jump, search, page, link and return. Review batch 09990 is reachable. #9999 has 999 cards. #10000 has 1,000 and the last card stays out of earlier Resolved results. | All snapshots reside in memory. |

One extra [PNG probe](../../.context/lipan/evidence/pty/unicode/png-status.json) outside the gallery returned 5 for U+0065 U+0301. In 0.1.2 [the rasterizer rejects multi-codepoint cells](https://github.com/microsoft/tui-test/blob/0.1.2/crates/tui-test/src/render/raster/draw.rs#L274-L276) before selecting a font. The emulator stored both scalars together. The second CJK character starts two cells after the first. The example retained literal `\u{1b}` and `\u{202e}` escapes. No normalization or screenshot editing was used.

## Test quality

[Verification summary](../../.context/lipan/evidence/verification.json) records the program hash shared by the release build, fresh rebuild, gallery and terminal checks. The checks compare native and PTY text after removing only trailing row padding. They do not grant visual approval.

| Level | What runs and what can fail |
| --- | --- |
| Component | [Isolated mounts](src/tests/components.rs) render the production document and row builders on `TestBackend`. They check 14/15/16-column clipping, narrow wrapping, wide continuations, combining marks, exact style cells, the empty list and unsupported schema. Page Down, End and Home actually scroll the setting widget. |
| Composition | [Persistent journeys](src/tests/interaction.rs) reuse one mounted instance per test. They exercise Tab, BackTab, clipping, wheels on both panes, click selection, search cancellation, modal isolation, nested origins and nonzero source anchors. [Data variants](src/tests/data.rs) change IDs, labels, order, shape and snapshot density. |
| Whole client | [Boundary probe](src/tests/boundary.rs) records navigation, applying N and issuing reads separately from focus, selected ID and painted content. Real key dispatch queues replies. The probe returns those replies through Lipan's message link, without timeouts. `native_tour` also executes the packet's steps through an `AutomationSession`. |
| Executable | [PTY runner](tools/pty_checks.py) checks current emulator viewports after normal events, including multiline bracketed paste with `q123t`, a real tab click, row click, wheel, narrow resize and restoration. The CLI wheel command takes no coordinates, so the test sends an SGR wheel-down report over the list. [POSIX check](tools/tty_check.py) observes raw mode, compares all tty attributes before and after, and checks mouse reporting, paste, focus, alternate screen and cursor sequences. |
| Generated | [Deterministic walks](src/tests/generated.rs) use seeds 1–32, 128 generated operations each, then a forced tiny/normal round trip. They check bounds, ordered active subsets against a separate snapshot scan, source dates, focus owner, marker, selection validity, future text and recovery. Failures print the seed, operation history and current screen. [Seed 7](../../.context/lipan/evidence/replay-7.log) covers a previously clipped split. |

The component mount is intentionally local. It does not stand in for a whole-client binding. No acceptance journey calls a callback to simulate its triggering key. The semantic host invokes normal typed actions for external ID requests only.

### Controlled faults

[Probe script](tools/measure.py) introduced these changes individually in a throwaway copy. Every failure was a Rust assertion with exit 101. Each restoration was verified against the original source and test hashes before rerunning the same exact test. [Mutations, commands, hashes and timings](../../.context/lipan/evidence/builds/measurement.json) are recorded together.

| Change | Actual detection | Restored result |
| --- | --- | --- |
| Replace the focused caption's `▸` with a space in `view.rs` | [`focus_marker_follows_tab`](../../.context/lipan/evidence/builds/focus-fault.log) found the list focused but the visible `▸ Settings` missing. | [Pass](../../.context/lipan/evidence/builds/focus-clean.log) |
| Also send a Diagnostics cursor change to the covered page in `client.rs` | [`diagnostics_own_arrow_keys`](../../.context/lipan/evidence/builds/overlay-fault.log) pressed Down from D1. The Settings selection and top moved from Key(18)/Section(9) to Section(1)/Section(1). | [Pass](../../.context/lipan/evidence/builds/overlay-clean.log) |
| Make snapshot lookup strictly earlier than the requested event in `fixture.rs` | [`h3_atomic_transition`](../../.context/lipan/evidence/builds/history-fault.log) found `15/24` alongside R2 and Entrance B1. The expected R3 was missing. | [Pass](../../.context/lipan/evidence/builds/history-clean.log) |

The normal tests found two useful real failures. Seed 7 exposed intrinsic list sizing that squeezed the focused pane out after a resize to 88 columns. Explicit bounds fixed it. A long result at a nonzero scroll position moved from near row 20 to row 34 during reflow even though the saved anchor was intact. Targeting a keyed source fragment on reflow fixed the visible offset. Both have focused regression tests.

## Architecture and change cost

| Path | Responsibility |
| --- | --- |
| [main.rs](src/main.rs) and [client.rs](src/client.rs) | Explicit file arguments, Lipan app policy, one root `Component`, typed messages and an injectable read/effect boundary. Applying N empties the old reconstruction and checks both sequence and generation before publishing a complete reply. |
| [fixture.rs](src/fixture.rs) | Format-1 decode, safe strings, consistency checks, registry order, sorted custom sections, reference resolution and last-snapshot-at-or-before-N lookup. Private fields have no destination. Unsupported envelope bodies remain borrowed [raw JSON](https://docs.rs/serde_json/latest/serde_json/value/struct.RawValue.html) only until the version check drops them. |
| [browser.rs](src/browser.rs) | Ordered row identities, view-local filters, selected and top anchors, surviving predecessor fallback and cross-links. Immutable bundle indices are independent of filtered display positions. Return points share row storage. |
| [view.rs](src/view.rs), [document.rs](src/document.rs), [dialog.rs](src/dialog.rs), [theme.rs](src/theme.rs) | Geometry, list windows, cards, captions, details, overlays, themes and grapheme-safe wrapping. The detail anchor names a logical source line and byte at a grapheme boundary. |
| [access.rs](src/access.rs) | Test-linked host projection and two sinks for committed semantic generations. No desktop adapter, accessibility server or production automation socket. |

**Released facilities.** Lipan supplies the event loop, terminal setup, reconciliation, keyed elements, `Tabs`, `List`, `ScrollView`, `Modal`, controlled `Input`, styles, pointer routing, focus requests, the [automation model](https://docs.rs/tui-lipan/0.62.0/tui_lipan/automation/), `TestBackend`, captured frames and polite live regions. Application state owns time, linking, logical anchors, shortcuts and the distinction between choosing and applying a row.

**Defaults adapted.** User keymaps, global quit interception, automatic contrast adjustment and decorative motion are off. Input owns typing. Overlays accept only local gestures and dismissal. The persistent digit shortcuts address the view tabs. Tab cycles the active content regions. The resize message takes focus below 60×18 and permits quit. The split starts at 88 columns. Single clicks select. Activating a journal item applies it. Removing the foreground from the selection style preserved marker and warning colors. A copied [palette](../../.context/lipan/evidence/pty/custom.json) changed the [focus cell](../../.context/lipan/evidence/pty/custom/override.json) from [#76DECE](../../.context/lipan/evidence/pty/journey/dark.json) to #F192F0 without a build. [NO_COLOR](../../.context/lipan/evidence/pty/monochrome/no-color.json) retained the chevron, focus triangle and warning sign with default cell colors.

**Custom work.** A list receives only the visible slice. The 0.62.0 semantic projection walks from list offset through the remaining supplied items. Sending all 10,000 would inflate the tree. A surrounding scroll view with bounded spacers translates wheel offsets to logical rows. Page keys and window placement use the application's row capacity. This ties display, scroll and accessibility to card heights. Wrapping details and resolving a key after reflow also add code. A new property generally touches the presentation type, detail builder, search and semantic description. A nested pane would additionally need geometry, focus ownership, saved state, wheel routing, clipping and modal tests. A new host action needs an advertised verb, a stable target, a message and stale-target coverage.

**Direct dependencies.** `tui-lipan = 0.62.0` is pinned exactly with default features disabled. Serde 1.0.230 with derive and serde_json 1.0.157 with `raw_value` handle the bundle. thiserror 2.0.24 supplies typed startup errors. unicode-segmentation 1.14.0 and unicode-width 0.2.3 handle cluster boundaries and terminal columns. No patched dependency. [Resolved graph and features](../../.context/lipan/evidence/host/dependencies.json) include 75 external packages across targets. Lipan 0.62.0, its macro crate 0.62.0 and lipan-render 0.1.3 declare MPL-2.0, absent from [Verona's license list](../../deny.toml). I compared locked metadata to the existing allow-list. Adoption needs a dependency and license decision. The prototype uses a separate workspace, manifest, target and lockfile. The trial measurements used only this isolated workspace. Repository checks for the draft PR ran separately after the baseline was frozen.

**Size.** [Per-file counts](../../.context/lipan/evidence/host/lines.json) use physical lines after rustfmt, including blanks and comments. They exclude generated files, Cargo metadata, the packet, report, fixtures and evidence.

| Category | Lines |
| --- | ---: |
| Rust UI, state, routing and executable | 2,395 |
| Rust offline data adapter, linked into the binary | 391 |
| Rust local semantic host, test only | 386 |
| Rust tests, harness and timing code | 1,993 |
| Python common-driver adjustment | 36 |
| Python PTY, tty and measurement checks | 396 |

### Future reader boundary

1. [CLI configuration inspection](../../crates/verona-cli/src/config.rs) and [`BUILTIN_SECTIONS`](../../crates/verona-config/src/schema.rs) → one host projection → `Checkout`. The host resolves the root, trust, selected profile, provenance, host overrides and trusted-execution decisions. It emits safe display values, canonical key segments, registered scopes and linked diagnostics. Keep credentials and raw configuration out of the UI, its errors and search.
2. [`SessionReader`](../../crates/verona-core/src/api.rs) → pin `head()` once → page `events(after, through)` from zero, excluding the lower cursor and including the upper boundary. Preserve internal records, unknown version metadata and durable sequence identities. `transcript` has the same bounds and can omit facts. The [wire gap](https://github.com/plx/verona/issues/400) matters for compound transitions.
3. For each valid `1..=H` request, pair `state_at(N)` with [`settings_at(N)` and applied layer references](../../crates/verona-cli/src/inspect/settings.rs). The host must project active entries, roles, then-current bodies and event sources using stable model identities. A card ID is presentation identity within a pinned session. No replay or inference from event names occurs in the client. A read error yields an unavailable projection, never cached head data.
4. Real reads need an owned worker, cancellation, batching and bounded caches off the UI path. Tag results by session, position and generation. The current adapter supplies a snapshot index into an immutable bundle. A real reader would supply owned projected rows. Today's `settings_at` also calls `state_at` internally. Measure that cost before choosing a cache, paging policy or coalesced host API. Any integration should keep core wiring in the host and Verona's types, runtime, logging and process rules in their existing owners.

## Accessible use

The [local adapter](src/access.rs) consumes the committed Lipan semantic tree and metadata collected when the real root built that view. Each JSON holds its native text and a projected tree from the same generation. At 96×28 dark the captures are as follows.

| Record | Generation | Selected, N | Live focus |
| --- | ---: | --- | --- |
| [Budget](../../.context/lipan/evidence/semantics/budget.json) | 54 | `key/budget`, 24 | Detail |
| [Resolved](../../.context/lipan/evidence/semantics/resolved.json) | 60 | `card/request`, 24 | List |
| [Retry](../../.context/lipan/evidence/semantics/retry.json) | 70 | `card/request`, 15 | List |
| [Journal](../../.context/lipan/evidence/semantics/journal.json) | 73 | `event/15`, 15 | List |
| [Help over Journal](../../.context/lipan/evidence/semantics/help.json) | 76 | `event/15`, 15 | Notes owned by the modal |
| [After Esc](../../.context/lipan/evidence/semantics/restored.json) | 79 | `event/15`, 15 | List, same screen as before Help |

Lipan provides application, group, tab, heading, list, item, scroll view, text, dialog and live status nodes. The projection retains parent/child relationships, name, value or description, bounds and clipping in cells, states, modal ownership and the native ID. It adds domain IDs, full descriptions, expansion and logical position/count for the windowed collection. Incidental layout nodes use Lipan's opaque IDs. These are suitable for a mounted tree and are never used as persistent model IDs. `Vec<Tree>` captures the publication. `Disconnected` declines it without invoking the projection closure.

`actions` lists the local host verbs. `native_actions` records available widget operations separately. A request with an old generation, absent row or disabled target fails before dispatch. The host queues `Focus` for the detail/list, `Select` or `Activate` for a visible row, or activation of a view tab through the same messages as ordinary input. [Tests](src/tests/accessibility.rs) verify uniqueness, reciprocal parentage, focus, bounds, privacy and action suppression under Help. Event 14 keeps its ID while moving from position 14/24 to 4/4. A rejected stale activation cannot apply it. A fresh activation does. Retry emits one concise polite announcement, “Event 15, permission mode plan”.

**Proposed host integration.** Use [AccessKit TreeUpdate](https://docs.rs/accesskit/latest/accesskit/struct.TreeUpdate.html) with a per-window identity map, complete initial tree and subsequent changed nodes including affected parents, the current focus target and live status. Convert clipped cell rectangles to client pixels using actual cell advance, line height, padding, viewport origin and scale. The host must track DPI and window changes, platform focus, screen coordinates and modal isolation. Map [ActionRequest](https://docs.rs/accesskit/latest/accesskit/struct.ActionRequest.html) to the advertised target and verb on the UI thread, revalidate the presented generation and return a new committed tree. A stale numeric slot is insufficient.

[Lipan desktop](https://github.com/tui-lipan/tui-lipan-desktop/blob/main/docs/accessibility.md) provides a precedent with native windows and `HostEvent::SemanticAction`. This terminal process owns no such window. A cooperating terminal or window host is required. No OS adapter, screen reader, text-selection bridge or platform accessibility service was exercised. A public list-item semantic override with stable ID and position/total, and a range-based window with controlled logical anchoring, would simplify this implementation. Those are local proposals.

## Measurements

Single host as above. [Build measurements](../../.context/lipan/evidence/builds/measurement.json) time synchronous Cargo invocations with Python's monotonic performance counter, including process startup and output collection. Dependencies were already fetched. The first dev build used a newly created target. Subsequent builds shared it. One caption changed from `Read only` to `Read-only` in the copy. The test warm-up compiled the harness before the five samples.

| Measurement | Observed |
| --- | ---: |
| Clean dev build, locked and offline | 26.282 s |
| Warm unchanged build | 80.01 ms |
| One-line change | 565.77 ms |
| Restore original line | 534.71 ms |
| Focused runs, 22 tests each | 308.45, 295.64, 304.27, 295.61, 310.48 ms |
| Focused median, failures | 304.27 ms, 0/110 |
| [Stress JSON](../../.context/lipan/evidence/load.json) file read, 5,435,186 bytes | 1.223 ms |
| Decode, validate and index, including themes | 46.951 ms |
| Mount and open Resolved | 2.183 ms |
| 100 completed jumps, median | 0.290 ms |
| p95 | 0.352 ms |
| Worst observed | 0.475 ms |

[Raw nanoseconds](../../.context/lipan/evidence/navigation.json) · [Release run](../../.context/lipan/evidence/timing.log) · [Measurement code](src/tests/load.rs). The optimized test binary ran alone at 96×28 on the packet's 10,000-event input. One untimed jump to 9999 preceded 100 alternating jumps to 10 and 9999. Timing starts before `g`, includes digit and Enter dispatch, reconstruction, rendering and `capture_frame`, and stops before assertions. The median averages one-based sorted positions 50 and 51. p95 uses position 95. File read, preparation and mounting are single observations. No PTY startup, physical display latency, persistent-store replay, memory profile or real accessibility host is included. Only macOS arm64 was exercised.

## Recommendation

**Keep Lipan in the evaluation. Defer adoption.** The strongest advantage was the ability to test real components, messages, visible cells and a committed semantic tree together. The largest cost was maintaining a controlled list window, focus ownership and logical reflow alongside the native defaults. The weakest failure path was a visually wrong viewport with correct internal state. Seed 7 and the nonzero-anchor test demonstrate why asserting only the state would miss it.

Keep the generation-checked read boundary, keyboard journeys, deliberate fault probes and paired semantic/viewport checks regardless of framework. Before selection, agree on the process-exit assertion, review the unlabelled galleries and settle license feasibility. Before production, measure actual historical reads and validate host accessibility with assistive technology. The comparative score, maintenance exercise and production-client decision remain open for independent review.
