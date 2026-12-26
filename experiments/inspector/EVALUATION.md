# Verona Inspector · Ratatui 0.30.2

**Baseline for independent review · 26 December 2026**

Ratatui produced a readable, responsive inspector. Its strongest result was diagnosing a wrong screen. A test can show the exact missing cell, the selected record and the read that actually fired. The largest cost was implementing focus, scrolling, links and accessibility alongside the drawing code.

**35 regular tests and 2 release stress tests passed.** A fresh, offline release build from the source archive passed all 37 together and reproduced the captured executable byte for byte. All 24 common frames have matching landmarks, styled cells and cursor evidence. The shared driver's final exit assertion required a local adjustment. [Reproduction and limitation](#direct-process-exit-check) · [Full result table](#coverage-and-evidence) · [Measurements](#measurements)

## Review in a minute

**Reviewing on GitHub?** The implementation, tests and this report are in the draft. Gallery, capture, log and checksum links open in the original evaluation worktree under `.context/ratatui/review/`. The exercise packet and generated evidence are kept locally.

[Full gallery](../../.context/ratatui/review/gallery/gallery.md) · [Manifest](../../.context/ratatui/review/gallery/manifest.json) · [Cross-checks](../../.context/ratatui/review/audit.json) · [Evidence checksums](../../.context/ratatui/review/SHA256SUMS)

| Question | Keys in one session | Representative viewport |
| --- | --- | --- |
| Why 50,000? | Type `/budgets.session.tokens` and press Enter twice. The project wins the merge with 5. Only the host controls this key, so the user layer supplies 50000. | [Budget · 96 × 28 · dark](../../.context/ratatui/review/gallery/budget-96x28-dark.png) |
| What survived? | Esc, `2`. The request, summary and final answer remain at 24/24. The edit was folded into the summary at #20. | [Resolved · 60 × 18 · light](../../.context/ratatui/review/gallery/resolved-60x18-light.png) |
| Where was the north gate? | `g15`, Enter. The read still says North gate. Press `[` for the preceding attempt and `]` for the retry. | [Retry · 140 × 42 · dark](../../.context/ratatui/review/gallery/retry-140x42-dark.png) |
| Which facts skipped the conversation? | `3` highlights the atomic retry. Type `/config.applied`, Enter, Down twice, Space to inspect #12. Esc, Enter pins it. Press `i` to see `accept-edits`. | [Journal · 140 × 42 · light](../../.context/ratatui/review/gallery/journal-140x42-light.png) |

`s` picks a checkout section. `d` opens diagnostics. Tab switches list and detail, arrows scroll, and Left/Right select an origin in detail. `o` follows the latest origin by default or the selected recorded layer. Esc retraces links one at a time. `h` goes to head. `?` opens Help, `t` toggles the palette and `q` quits from a main view.

## How to reproduce

Work from the checkout root. The executable builds independently and accepts explicit file arguments. To run the fixture tests and gallery, place the separately supplied, unchanged exercise packet at `docs/ratatui/` relative to this root.

Check the evidence with `(cd .context/ratatui/review && shasum -a 256 -c SHA256SUMS)` and check the original inputs from the checkout root with `shasum -a 256 -c .context/ratatui/review/packet.sha256`. The generated `load.json` is raw synthetic input and intentionally includes test canaries. They are absent from the captured screens, semantic records and run logs.

| Item | Recorded value |
| --- | --- |
| Verona base | `857ccc42f265a7386cb613b97c9bacc935a6a0dd` in the assigned worktree. The brief cites `e95992b0c009c99a6385eef7c82eff05896aeba3` as its reference. I kept the actual checkout. |
| Frozen code, tests and lock | `bc3b8649b6451a0e0a4f1ef29d94f25a692b2268` · [source archive](../../.context/ratatui/review/inspector-source.tar) SHA-256 `8e864db6a658b7514f35911999d3c80cb299c728aa498a8e6277c5ce4db1b20e` |
| Release binary | `.context/ratatui/target/release/inspector` · SHA-256 `bbcbd421d389792e05c2f1715b9f193e4d387b8a5ed0e531ad1e54864aacbefe` · [independent rebuild log](../../.context/ratatui/review/rebuild.log) |
| [Host and tools](../../.context/ratatui/review/host.txt) | macOS 27.2.1 arm64, Apple M4 Max, 16 logical CPUs, 64 GiB. Rust and Cargo 1.100.1, LLVM 23.1.5, Clippy 0.1.100, rustfmt 1.11.0, Python 3.15.0. One implementer, no parallel agents. About 53 minutes including verification and reporting. |
| Scope | One synthetic, read-only bundle at a time. Separate Cargo workspace, target and lock. No Verona dependency, real configuration, model, tool execution, writes to the data, session resume or production changes. |

### Clean build, tests and launch

Commands use a fresh target and evidence directory. Run in one shell with the packet present. A new machine needs the Rust toolchain and a one-time `cargo fetch --manifest-path experiments/inspector/Cargo.toml --locked`. All reported builds and tests ran offline after fetching. Use Python 3.11+ with assertions enabled.

```sh
p=experiments/inspector
m="$p/Cargo.toml"
k=docs/ratatui
mkdir -p .context/ratatui
work=$(mktemp -d "$PWD/.context/ratatui/replay.XXXXXX")
export CARGO_TARGET_DIR="$work/target"
export LANG=en_US.UTF-8 LC_ALL=C.UTF-8
unset NO_COLOR INSPECTOR_SEED INSPECTOR_EVIDENCE INSPECTOR_STRESS
mkdir "$work/semantic"
(cd "$k" && python3 -B tools/check.py && python3 -B tools/capture.py --plan)
python3 -B "$k/tools/check.py" --stress "$work/load.json"

cargo fmt --manifest-path "$m" -- --check
cargo build --manifest-path "$m" --locked --offline
cargo clippy --manifest-path "$m" --locked --offline --all-targets -- -D warnings
cargo test --manifest-path "$m" --locked --offline checks::interaction::
INSPECTOR_EVIDENCE="$work/semantic" cargo test --manifest-path "$m" --locked --offline
INSPECTOR_SEED=14400 cargo test --manifest-path "$m" --locked --offline generated_interactions -- --nocapture
cargo build --manifest-path "$m" --locked --offline --release
program="$CARGO_TARGET_DIR/release/inspector"
"$program" --data "$k/inputs/gate.json" --themes "$k/inputs/themes.json" --theme dark
```

Substitute `gap.json` or `empty.json` for the data and `light` for the other theme. Press `q` to return to the shell.

### Stress, timing, controlled faults and real terminals

```sh
INSPECTOR_STRESS="$work/load.json" INSPECTOR_EVIDENCE="$work" \
  cargo test --manifest-path "$m" --locked --offline --release checks::stress:: \
  -- --ignored --test-threads=1 --nocapture
INSPECTOR_STRESS="$work/load.json" \
  cargo test --manifest-path "$m" --locked --offline --release \
  -- --include-ignored --test-threads=1
python3 -B "$p/checks/measure.py" --out "$work/measure"

export PATH="$PWD/.context/ratatui/tools:$PATH"
tui-test --version
python3 -B "$p/checks/terminal.py" --cli tui-test --program "$program" --out "$work/terminal"
python3 -B "$k/tools/capture.py" --cli "$p/checks/tui-test-direct" \
  --program "$program" --out "$work/sample" --size 96x28 --theme dark
python3 -B "$k/tools/capture.py" --cli "$p/checks/tui-test-direct" \
  --program "$program" --out "$work/gallery"
python3 -B "$p/checks/verify.py" --program "$program" --evidence "$work" > "$work/audit.json"
```

The CLI is the [Microsoft tui-test 0.1.2 Apple Silicon release](https://github.com/microsoft/tui-test/releases/tag/0.1.2), using Alacritty 0.26.0 and portable-pty 0.9.0. This checkout has a local `.context/ratatui/tools/tui-test`. Its SHA-256 is `4899b37429cabec697abe7013284ca3075bebc4d0f270f0009a19dc2fc03207b`. The CLI and fonts are separate prerequisites. The PTY daemon needs permission to open terminals and create its session files. Python checks use the standard library, including Unix `termios`. Other operating systems, emulators and terminal width policies remain untested.

Use [the supplied render profile](../../docs/ratatui/inputs/tui-test.toml) with JetBrains Mono Regular, size 16, 8 px content padding, no window chrome. [Fontconfig order](../../.context/ratatui/review/fontconfig.txt) begins with JetBrains Mono, Andale Mono, Courier New and Courier. The [primary font charset](../../.context/ratatui/review/font-charset.txt) covers every non-ASCII character in these 24 views. The renderer does not identify its actual fallback face per glyph. The separate Unicode journey checks the emulator text and buffer cells. Keep the same installed fonts and locale for comparison. The driver uses `TERM=xterm-256color` and `COLORTERM=truecolor`. An inherited `NO_COLOR=1` suppressed colors during an early sample, so unset it for the gallery.

### Direct process exit check

**Blocked with the stock exit assertion. Pass with the local adapter.** The first real dark 96 × 28 tour reached all four scenes. The final `wait exit` succeeded, then `expect exit-code 0` failed. With this CLI, direct `run` sessions returned the process code in `state.exited` and null in the shell field `last_exit`. The unmodified check also failed for `/usr/bin/true` expecting 0 and `/usr/bin/false` expecting 1. Reproduce by omitting `--cli` from the sample command and choosing a fresh output path.

The [small executable adapter](checks/tui-test-direct) passes all other commands directly to the pinned CLI. Only after the driver's wait does it check that `exited` is the expected integer and `exit_signal` is null. [`exit_adapter`](checks/terminal.py) verifies both correct and incorrect expectations against those two programs. [Actual results](../../.context/ratatui/review/terminal/terminal.json) also include a clean Inspector exit, cursor and terminal flags. The packet, input sequence, emulator, rendering and image capture are unchanged. Use the same exit treatment before comparing implementations. No cross-worktree orchestration was attempted.

## Coverage and evidence

Unless linked separately, test names below are in [checks/interaction.rs](checks/interaction.rs). All use real input routing on a persistent terminal. [Regular results](../../.context/ratatui/review/tests.log) · [Release stress results](../../.context/ratatui/review/stress.log) · [Real terminal results](../../.context/ratatui/review/terminal/terminal.json)

| ID | Status | Input, test and observed result | Limit or additional evidence |
| --- | --- | --- | --- |
| C1 | Pass | `c1_checkout_budget` uses search and two Enters. Merged 5 from project, applied 50000 from user, earlier user source and host-only reason are visible. | [Budget](../../.context/ratatui/review/gallery/budget-96x28-dark.png). At 60 columns scroll for earlier sources. |
| C2 | Pass | `c2_field_authority_precedence_and_blocked_check` searches four leaves. Personal profile `careful` gives high, flags win over five earlier sources, LSP true becomes false and the untrusted command is disallowed. | No execution capability. [Contract tests](checks/contract.rs) distinguish absent, unknown, false, zero and redacted. |
| C3 | Pass | `c3_diagnostic_restores_conflicting_filter_and_anchor` finds one quoted `audit.east` key, cancels shortcut-like text, accepts zero results and follows D1 to `permissions.denny`. Esc restores the exact prior viewport. | Also tests a nonempty conflicting search. Section picker reaches all 21 sections. |
| C4 | Pass | `c4_redaction_controls_and_search_surface` opens credentials and the quoted heading. Literal escapes replace control and direction codes. The sentinel prefix finds zero rows on all three surfaces in gate and gap. | [Components](checks/components.rs) check wide cells and combining marks. PTY verifies the actual Unicode text. No sentinel search screenshots. |
| H1 | Pass | `h1_no_future_results_or_titles` moves from the three head cards to #10 running and #11 completed. No future result or later session title on screen, in search results or in the #10 tree. | The operation status comes from the provided body. #1 also exercises an empty prefix. |
| H2 | Pass | `h2_recorded_modes_layers_and_checkout` steps #11–14, opens `i` and follows layer #12. The same three cards remain. Modes are default, accept-edits, plan, plan. #12 is internal and #14 retains the explicit choice. | Checkout screen unchanged at each step. Alternate data also exercises a non-null override. |
| H3 | Pass | `h3_atomic_retry_and_unprojected_event` steps #14 → #15 → #14. Review A1 remains. B1/R2 and B2/R3 exchange atomically. Space shows the internal journal event. | [Deliberate reconstruction failure](../../.context/ratatui/review/measure/history-fault.log) exposes the wrong combination. |
| H4 | Pass | `h4_summary_and_both_directions_of_origin_navigation` shows the edit at #19, request and summary at #20, closed scopes, searchable edit in Journal and the summary link to #20. Esc restores the card, `h` returns to #24. | `nested_origins_restore_each_view_and_anchor` also checks a return through two links. |
| H5 | Pass | `h5_journal_selection_pin_effects_and_rejected_jumps` filters to #2, #3, #12, #14. Space keeps N at 24. Enter applies #12. `]` reaches hidden #13 and clears the filter. Invalid jumps keep N and produce no effects. | Empty input, signs, text, zero, past head and integer overflow tried in both session views. |
| H6 | Pass | `h6_gap_unknown_schema_and_empty_checkout` and [`other_bundles`](checks/terminal.py) see unavailable #25–26, readable v99 metadata, #24 recovery and no stale head values. Empty checkout keeps 20 sections and both views explain the absent session. | [Unknown payload test](checks/contract.rs) supplies non-string content and verifies it never enters the model. |
| U1 | Pass | `u1_resize_detail_and_help_keep_logical_anchors` traverses all four grids in both directions with a scrolled detail and Help. Query, N, identity, anchor and focus survive. Theme toggling leaves text unchanged. | `overlay_owns_arrows_and_pointer` and `pointer_navigation_wheel_and_clipped_click` check isolation, hit bounds and scroll under the pointer. |
| U2 | Pass | `u2_late_read_cannot_replace_current_panels` holds #11, accepts #15 first and then delivers #11 with Recorded open. The exact screen, layer, permission mode and R3/B2 stay current. Re-requesting the same N rejects the older serial. | Controlled host with real reads and no sleeps. The executable reads synchronously. |
| U3 | Pass | [Gallery](../../.context/ratatui/review/gallery/gallery.md) and [terminal.py](checks/terminal.py) operate the release through PTYs. All 24 stable frames, paste, live resize, navigation clicks, row selection, wheel, Help isolation, tiny quit, cursor and mode restoration passed. | Stock post-exit assertion **Blocked** as detailed above. The separate terminal test checks process state directly. |
| U4 | Pass | [`u4_stress_journey`](checks/stress.rs) jumps, pages, filters, follows #9990 and returns. At #9999, 999 active cards include `Review batch 09990`. Batch 10000 is absent from Resolved including its tree and search, reachable in Journal and present at head with 1,000 cards. | Synthetic in-memory data, 10,000 durable rows. |

`every_gate_boundary_in_both_directions` walks all 24 positions backward and forward. It checks ordered card IDs, rendered titles, revision, scope, mode, pinned row, event kind and summary against separately read JSON. It also exercises both endpoints. [Alternate input tests](checks/contract.rs) reverse keys and cards, rename IDs and session, skip snapshots, add an array under a quoted section, and reject invalid references.

### Visual inspection and theme changes

I inspected all 24 full-size PNG files. At 60 × 18 one pane leaves room for the decisive values. Scrolling or drilling in is necessary for long sources and bodies. At 96 × 28 the diagnostic sits next to the key and the two-line journal rows retain their event kind. At 140 × 42 all 24 events fit alongside details. Short results leave substantial open space on that grid. The selected row has a bar and the focused pane has a triangle. The pinned event also has a diamond. Independent aesthetic review and any approval of visual baselines remain open.

[Normal](../../.context/ratatui/review/terminal/normal.png) · [Copied palette](../../.context/ratatui/review/terminal/custom-accent.json) · [Pink accent](../../.context/ratatui/review/terminal/override.png) · [Colors disabled](../../.context/ratatui/review/terminal/monochrome.png)

The same release binary in three fresh sessions gave `#76dece`, `#ff71ad` and `default` at the brand and focused heading. Text stayed identical with visible focus and `! host only`. [verify.py](checks/verify.py) checked 77,184 cell records across 24 frames, no active hyperlinks, hidden cursors, 12 matching dark/light text pairs, input and executable hashes, and the four matching semantic screens. It makes no visual approval decisions.

I repeated the complete tour with six more fresh sessions. [All 50 file hashes matched](../../.context/ratatui/review/repeat.json), including 24 PNG files, 24 viewport JSON files, the manifest and the index. Repeat the gallery command with a different output directory and compare it to the first with `diff -rq`.

## Test quality

| Level | What passes through production code | Independent observation |
| --- | --- | --- |
| [Component](checks/components.rs) | Mount setting documents, card and journal widgets in native buffers. Move the actual scroll model by page, start and end. | Width threshold ±1, empty and unavailable content, exact styled cells, selected and focused markers, clipping, spaces, blank lines and grapheme boundaries. |
| [Composition](checks/interaction.rs) | Keep the same settings and history browsers mounted across resizing, filters, dialogs, wheel and cross-links. | Compare restored viewports, source offsets, visible bounds, selected identities and modal ownership. |
| [Whole client](checks/mod.rs) | Feed Crossterm events to `App::handle` and draw through `Terminal<TestBackend>`. A host observes `Open`, `Apply` and `Read` and can hold real replies. | Assert effects separately from cells and the captured tree. Each publication matches the completed frame number. No alternate input implementation. |
| [Executable](checks/terminal.py) | Actual binary under Alacritty, plus a separate OS pseudo-terminal for raw flags. | Read the current viewport after input. Compare terminal attributes before and after, mouse/paste/alternate-screen toggles, cursor visibility and process exit. |
| [Generated](checks/generated.rs) | [Seeds 14400–14431](../../.context/ratatui/review/semantic/generated.txt), 128 operations each, 4,096 operations and 5,707 input events. | Bounds, identity, single focus, modal ownership, recovery and absence of future cards against an independent prefix lookup after each event. Failure prints the seed and ordered operation prefix. [Seed 14400 replay](../../.context/ratatui/review/replay.log) passed. |

Two debugging lessons mattered. The native backend can retain old storage under the second column of a wide glyph after a diff. The visible text helper walks glyph widths, while isolated buffers and the actual PTY check Unicode separately. Also, a search during a delayed read could use the retained previous prefix. The fix keeps that prefix for selection reconciliation only. `pending_position_never_filters_the_previous_snapshot` guards the search, and `back_from_diagnostic_keeps_an_unrelated_history_reply` guards an arriving result across navigation.

### Three real faults

[measure.py](checks/measure.py) changed one production site at a time in a disposable copy with the [same hashes](../../.context/ratatui/review/measure/code.json). Each test compiled, failed at its designated assertion with exit 101, then passed after byte restoration. Tests were unchanged. [All restored](../../.context/ratatui/review/measure/all-restored.log) passed. The five measured warm interaction runs had **0 failures in 110 test executions**.

| Local change | Failing test and diagnostic | Clean rerun |
| --- | --- | --- |
| [Blank the focused heading marker](../../.context/ratatui/review/measure/focus.diff) | [`focus_marker_is_painted_independently_of_selected_row`](../../.context/ratatui/review/measure/focus-fault.log) read a space where the first list cell required `▸`. | [Pass](../../.context/ratatui/review/measure/focus-restored.log) |
| [Send Down through Help](../../.context/ratatui/review/measure/modal.diff) | [`overlay_owns_arrows_and_pointer`](../../.context/ratatui/review/measure/modal-fault.log) caught the covered selection changing from `event/15` to `event/16`. | [Pass](../../.context/ratatui/review/measure/modal-restored.log) |
| [Resolve #15 at #14](../../.context/ratatui/review/measure/history.diff) | [`h3_atomic_retry_and_unprojected_event`](../../.context/ratatui/review/measure/history-fault.log) missed R3 and printed 15/24 with R2 and Entrance B1 still present. | [Pass](../../.context/ratatui/review/measure/history-restored.log) |

## Architecture and change cost

**Framework facilities.** [Ratatui](https://docs.rs/ratatui/latest/ratatui/) supplies frame layout and caching, styled lines and spans, blocks, clearing, native widgets, buffer diffing and [TestBackend](https://docs.rs/ratatui/latest/ratatui/backend/struct.TestBackend.html). [Crossterm events](https://docs.rs/crossterm/latest/crossterm/event/index.html) carry keys, mouse, resize and bracketed paste. The terminal adapter enables and clears the extra modes around Ratatui initialization and restoration.

**Application responsibilities.** [data.rs](src/data.rs) decodes only named fields, escapes controls, groups quoted paths, validates references and builds immutable indices. Unknown event versions retain safe envelope metadata and discard opaque payloads. [browse.rs](src/browse.rs) shares immutable row identities between link bookmarks. It reconciles a vanished selection by walking back to the nearest survivor. [app.rs](src/app.rs) keeps a separate journal cursor and chosen N, resolves the last snapshot starting at or before N, and rejects replies whose position or request serial is stale. [Input](src/app/input.rs) prioritizes text entry and modal ownership. [Layout](src/ui/mod.rs), [rows](src/ui/rows.rs), [dialogs](src/ui/dialog.rs) and [documents](src/ui/document.rs) own responsive geometry, cell hit testing with the semantic tree, grapheme wrapping and source-line plus byte anchors. Only visible list rows become widgets.

**Interpretations.** A fresh slash starts a replacement query. Esc before acceptance leaves the previous result intact. Matching uses lowercase literal substrings. The first Resolved visit at head selects the last active item. A new time keeps surviving card identity. A link saves the displaced page, and choosing a main tab explicitly ends the return chain. Recorded opens on the newest reference in supplied order. Format 1 supplies the role, title and body, so the tool preview uses those words directly. Historical headers use the stable session ID and omit the later title. The layout splits at 86 columns and asks for a resize below 60 × 18.

### Code and dependency cost

[Counts](../../.context/ratatui/review/audit.json) come from `counts` in [verify.py](checks/verify.py). Count physical nonblank lines excluding lines whose first nonspace characters are Rust `//` or Python `#`. Count attributes, braces and Python docstrings. Exclude manifests, lockfiles, generated files, packet, documents and evidence. Each file counts once.

| Responsibility | Lines | Files |
| --- | ---: | --- |
| Application | 2,852 | `src/` excluding the next two rows. Includes fixture projection, focus, layout and semantic construction at widget sites. |
| Launch and terminal adapter | 113 | [main.rs](src/main.rs), [terminal.rs](src/terminal.rs) |
| Semantic interface and sinks | 194 | [semantic.rs](src/semantic.rs). The action dispatch and component call sites are part of application cost. |
| Rust tests and driver | 1,959 | `checks/*.rs` |
| External checks, measurements and evidence checks | 514 | `checks/*.py` |
| Capture CLI adapter | 15 | [tui-test-direct](checks/tui-test-direct) |

The experimental binary accounts for 3,159 Rust lines. The 2,488 additional lines support verification. There are no downstream framework patches or added Rust test dependencies.

[Manifest](Cargo.toml) and [lock](Cargo.lock) pin the measured graph. Ratatui 0.30.2 uses `default-features = false` with `crossterm` and `layout-cache`. Direct dependencies also include Crossterm 0.29.0, [Serde](https://docs.rs/serde/latest/serde/) 1.0.230 with derive, [serde_json](https://docs.rs/serde_json/latest/serde_json/value/struct.RawValue.html) 1.0.157 with `raw_value`, [thiserror](https://docs.rs/thiserror/latest/thiserror/) 2.0.24, [unicode-segmentation](https://docs.rs/unicode-segmentation/latest/unicode_segmentation/) 1.14.0 for grapheme boundaries and [unicode-width](https://docs.rs/unicode-width/latest/unicode_width/) 0.2.3 for cell widths. Recheck both Unicode crates, the backend and real emulator together when upgrading.

[Resolved dependencies](../../.context/ratatui/review/dependencies.txt) · [Metadata licenses](../../.context/ratatui/review/licenses.tsv) · [Verona policy](../../deny.toml). Of 95 external locked packages including platform-specific ones, the declared terms have an allowed path using MIT, Apache-2.0, Unicode-3.0 and Zlib, treating legacy slash expressions as alternatives. This was a metadata check. No advisory audit or formal `cargo deny` run was performed. Before shipping, use the root dependency policy and gates, review duplicate versions, keep UI dependencies out of the pure crates and preserve `verona-cli` as the only product binary. This separate experiment leaves product CI and the root workspace untouched.

### What would change in Verona

| Host boundary | Presentation path into this UI |
| --- | --- |
| [Checkout inspection](../../crates/verona-cli/src/config.rs), [registry](../../crates/verona-config/src/schema.rs), [layered settings](../../crates/verona-config/src/load.rs) | The host discovers and validates the checkout. Project `BUILTIN_SECTIONS`, custom sections, profile, trust, merged leaves and ordered origins. Supply per-key applied values from the appropriate authority, including `host_settings` and `execution_settings`. Redact before model construction, provide safe diagnostics with stable target IDs and never import a raw config dump. |
| [SessionReader](../../crates/verona-core/src/api.rs) | Pin `head()` once. Page `events(after, through)` from `Seq::ZERO` with exclusive start and inclusive end, preserving unknown and internal records. Use durable session and sequence IDs for rows. `transcript` may omit durable facts. Build ordered cards from `state_at(N)`, with stable entry IDs, then-current bodies and contributing sequences. |
| [Recorded settings](../../crates/verona-cli/src/inspect/settings.rs) | Request `settings_at(N)` and the corresponding `state_at(N)` for N ≥ 1. Project controls and applied layers at that same position. Keep missing fields distinct from failed reads. Deliver a result keyed by session, N and generation. Keep the journal readable across failures. |

A production host would do store work off the draw path, cache immutable pages and projections, and avoid replaying a prefix for every key. Here a synchronous host returns an index into preloaded fixture states. The real reader may need separate field-level errors and shared reconstruction work, since `settings_at` already calls `state_at`. Client-only frames cannot supply every compound transition covered by [#400](https://github.com/plx/verona/issues/400).

An extra inspected property usually touches projection, the document and possibly the search predicate. Adding a nested pane cuts across geometry, modal traversal, keyboard and pointer routing, resize restoration and parentage. A new accessible action must be advertised by the component, resolved against its current target and tested for stale delivery. Two useful upstream additions would be an optional per-frame widget visitor exposing clipped geometry and an API returning source offsets for wrapped lines. Both are proposals. The baseline uses ordinary public APIs.

## Accessible use

[The live interface](src/semantic.rs) emits the following snapshots through the [same draw path](src/ui/mod.rs) at **96 × 28 dark**. Each file includes screen lines and a semantic tree. The executable uses a no-op publication sink and retains the same tree for pointer hits. Tests capture the publication, count it once per frame and check its frame and generation. The first four screen arrays match the corresponding PTY viewport line for line after removing right padding.

| Capture | View and N | Selected | Focus | Frame / generation |
| --- | --- | --- | --- | ---: |
| [Budget](../../.context/ratatui/review/semantic/budget.json) | Settings, 24 | `key/budget` | `detail/key/budget` | 25 / 52 |
| [Resolved](../../.context/ratatui/review/semantic/resolved.json) | Resolved, 24 | `card/final` | `card/final` | 27 / 56 |
| [Retry](../../.context/ratatui/review/semantic/retry.json) | Resolved, 15 | `card/request` | `card/request` | 31 / 65 |
| [Journal](../../.context/ratatui/review/semantic/journal.json) | Journal, 15 | `event/15` | `event/15` | 32 / 67 |
| [Help](../../.context/ratatui/review/semantic/help.json) | Journal, 15 | `event/15` retained | `text/Help` | 33 / 69 |
| [After Esc](../../.context/ratatui/review/semantic/restored.json) | Journal, 15 | `event/15` | `event/15` | 34 / 71 |

[Accessibility checks](checks/accessibility.rs) verify unique IDs, reciprocal parentage, one live focus, bounds clipped to parent, redaction, position and total for visible items, modal ownership and restored focus. Roles include window, tabs, lists and items, documents, dialog, button, status and text input. Stable IDs derive from domain identity within the loaded bundle. Names and descriptions come from safe component data. The tree includes enabled, selected, expanded and focus states where applicable. Under Help only the window, dialog, close button and help document participate.

Requests support focus, activate, scroll and dismiss where advertised. A focus request for #16 moves the browse cursor. A stale activation and a fresh request for the filtered-out ID both fail. Activating #12 produces the actual apply, read and navigation effects through the same dispatcher used by pointer input. A [one-shot announcement](../../.context/ratatui/review/semantic/announcement.txt) says “Event 15 of 24. Permission mode plan.” The mode can be spoken without repeating the entire viewport.

**Proposed platform mapping.** A host could intern stable path IDs as persistent numeric node IDs, supply initial tree metadata, then send changed nodes, updated child lists and focus atomically via AccessKit 0.25.2 [TreeUpdate](https://docs.rs/accesskit/latest/accesskit/struct.TreeUpdate.html). Convert cell rectangles to host-local physical pixels with measured cell advance and line height, viewport offset, content padding and scale. Intersect with the visible region and let the window adapter supply its screen transform. The host must own the actual window, focus changes, event loop and adapter lifetime. Route [ActionRequest](https://docs.rs/accesskit/latest/accesskit/struct.ActionRequest.html) by target tree, target node and action, validate optional data, and associate the local generation when queuing it. Never reuse an old node ID for different content.

**Platform limits.** This trial includes no OS accessibility bridge or screen-reader testing. A standalone terminal process does not own the emulator window. Host cooperation, action lifetimes, accessible text editing, navigation to off-screen items and announcements still require implementation and real assistive technology testing.

## Measurements

[Build and test samples](../../.context/ratatui/review/measure/results.json) · [Commands and outcomes](../../.context/ratatui/review/measure.log) · [Raw navigation samples](../../.context/ratatui/review/timings.json)

On the host above, [measure.py](checks/measure.py) timed Cargo subprocess wall time with `perf_counter_ns`, an empty temporary target, a byte-identical source copy and already fetched dependencies. Dev builds and tests used default profiles and normal parallelism. The mutation checks followed the timing runs.

| Dev operation | Observed wall time |
| --- | ---: |
| Clean build | 6.667 s |
| Unchanged builds, five runs | 89.522, 87.031, 146.098, 76.120, 111.733 ms. Median 89.522 ms |
| Change `READ ONLY` to `READ-ONLY` on one line | 608.753 ms |
| Restore the line and rebuild | 588.714 ms |
| Prime focused tests including compilation | 2.777 s |
| Warm `checks::interaction::` runs | 1.337, 0.633, 0.580, 0.621, 0.747 s. Median 0.633 s |
| Separate empty-target release rebuild | 6.60 s as reported by Cargo |

The [release measurement](checks/stress.rs) uses the unchanged generator's 5,435,186-byte file. One timed read, decode, validation and indexing pass took **37.560 ms**. App setup, themes, head reconstruction and the first 96 × 28 frame took **0.489 ms** separately. OS file caches were uncontrolled.

After switching to Resolved and one untimed `g9999` plus Enter, the benchmark alternated `g10` and `g9999` plus Enter 100 times, starting at #10. Every key went through normal dispatch and a completed `TestBackend` draw including semantics. Each result checked N and the active row count. The second interval isolates only the final Enter in those same jumps. Sort each set of 100 nanosecond durations, average positions 50 and 51 for the median and take position 95 for p95.

| Interval | Median | p95 | Worst |
| --- | ---: | ---: | ---: |
| Whole jump, first key through completed final frame | 273.292 µs | 350.958 µs | 402.625 µs |
| Enter through completed final frame | 59.833 µs | 75.916 µs | 99.000 µs |

These numbers exclude PTY startup, terminal painting, production replay and platform accessibility delivery. There was no skipped timing. This single run on a shared machine measures the supplied fixture. Searches scan their domain, and a large wholesale replacement can make the preceding-survivor search quadratic. Long documents are reflowed on each draw. Those workloads need separate profiling before production.

## Recommendation

**Advance Ratatui to the independent review and maintenance exercise.** Native buffers make rendering failures unusually easy to localize. The central risk is keeping the focus model, clipped geometry and semantic actions consistent when a pane or asynchronous read changes what is visible. The most concerning failure found here was a pending search that could expose a previous snapshot. Keep the generation-checked read boundary, the independent history walk and the paired screen, semantic and effect assertions regardless of framework choice.

### Provisional self-assessment

Only this baseline was evaluated. The two criteria that depend on paired visual review or a follow-up change are provisional. The common exit assertion must have a consistent treatment before selection.

| Criterion | Weight | Score / 5 | Points | Basis |
| --- | ---: | ---: | ---: | --- |
| Correctness and navigation | 25 | 5 | 25 | All specified paths exercised, including all gate boundaries and stale reads. |
| Testability and diagnosis | 25 | 4 | 20 | All three faults exposed. Extra semantic observation and a CLI adapter were necessary. |
| Readability and visual review | 15 | 4 | 12 | Full gallery and legible compact views. Independent comparison remains open. |
| Change cost and framework fit | 15 | 3 | 9 | Direct rendering is simple. Focus, wrapping and action geometry impose maintenance work. The change exercise is pending. |
| Accessibility path | 10 | 3 | 6 | Live inspectable trees and safe actions. Host ownership and AT delivery remain unresolved. |
| Responsiveness and development loop | 10 | 5 | 10 | Sub-millisecond measured jumps and consistent test outcomes. |
| **Total** | **100** | | **82** | Sum of weight × score / 5. |

The clearest remaining evidence would be a blind gallery review, the same small maintenance task on frozen code, and an owned-window prototype exercised with assistive technology. Defer production client design until the historical projection and host boundaries are settled.
