# Ratatui Inspector · second round

Part of [Verona #144](https://github.com/plx/verona/issues/144). Work independently in the Verona environment. Use the code, packet and first report in this checkout. Keep the other implementation and its results out of this task.

| Item | Assignment |
| --- | --- |
| Working branch | `eval/ratatui-round-2` |
| Frozen parent | [#1601](https://github.com/plx/verona/pull/1601) · `plx/szpt8` · `8bc81d47a2da4fc8f0826642aff403bdbd5cec2c` |
| Application | [experiments/inspector](../../experiments/inspector/) · [first report](../../experiments/inspector/EVALUATION.md) |
| Contract | [Original interaction and acceptance cases](CONTRACT.md) |

Read the root working agreement and review checklist. Check that this packet and the matching application are present. Record the actual starting commit, host, Rust version, framework version and start time. The parent and the first report are frozen. This assignment supersedes the first round's local delivery instructions.

Work on the **existing stacked draft**. Send changes only to its working branch when supported. If your host returns a patch for the coordinator to apply, deliver the complete patch and report through the task. Never update the parent, rebase onto main, open a duplicate PR, mark ready, merge or close anything. Keep all application changes in the isolated Inspector workspace. Leave the engine, interactive loop, root manifests, CI and dependency policy alone.

## 1. Establish what fails before editing

Run from the repository root with Python 3.11+ and the pinned toolchain. Use the commands below as a reproduction guide. Record each result, even if another step fails.

```sh
kit=docs/ratatui
app=experiments/inspector
manifest="$app/Cargo.toml"
run=$(mktemp -d)
export CARGO_TARGET_DIR="$run/target"
python3 -B "$kit/tools/check.py" --stress "$run/load.json"
python3 -B "$kit/tools/capture.py" --plan
python3 -B "$kit/tools/capture.py" --comparison --plan
cargo test --locked --release --manifest-path "$manifest"
python3 -B "$kit/probe.py" .
```

The last command appends five probes to a temporary copy. Require five actual test results. Preserve the first assertion and relevant screen or focus for each failure. Separate build, infrastructure and probe defects from UI failures. The probes are hypotheses. If a probe assumes the wrong behavior, explain it with evidence and correct only the test setup needed to evaluate the intended invariant. Preserve the initial outcome. Do not weaken a check to make it pass.

| Probe | Intended invariant |
| --- | --- |
| Diagnostic return | Hold the reply for event 15, follow D1 in Settings, deliver 15, go back and reopen Resolved. R3, Entrance B2 and three active cards must agree. |
| Recorded timing | Opening the dialog before or after the reply yields the same focus and default origin within this implementation. Following it leaves N at 15. |
| Filter predecessor | Filter the completed read at 11, step to 10, clear the filter. The nearest surviving predecessor of the missing read is the plan. |
| Resize and click | After Home and End at 140×42, shrink Journal to 60×18. Clicking event 19 selects it with N still 24. Check whether that visible row stays under the pointer. Treat positional stability as a proposed usability improvement. |
| Semantic row | After filtering Journal, the semantic position, painted label, pointer selection and activation by ID must agree on event 14. |

Fix confirmed defects with focused permanent regressions. Use distinct test names so the probes still run. Rerun the original suite and probes. Record a checkpoint before starting the feature, ideally a separate commit. Keep the probes and original inputs stable.

## 2. Measure one maintenance change

In **Recorded settings**, implement a discoverable `v` toggle answering “What changed since the preceding event?” Compare only role, permission mode, explicit model override and applied layer references at N against N−1. Show the changed fields and direction, the comparison positions, and an explicit empty result. Distinguish absent values, no predecessor and unreadable history. Keep N fixed, preserve the underlying filters and anchors, and restore focus on dismissal. Expose a named semantic toggle and its state through the existing adapter. Use the same action path for input and programmatic testing.

| Position | Required observation |
| --- | --- |
| 12 | Mode changes from `default` to `accept-edits` and layer 12 appears. |
| 14 | Layer 14 appears while mode stays `plan`. |
| 15 | The scope changes and the four settings stay the same. |
| 1 | There is no previous event. Avoid any read of event zero. |
| Damaged archive | Show unavailability at 25 and 26. Return to 24 without stale values. |

Use the supplied snapshots. Preserve the existing delayed-read protections and handle changes of position without leaking future data. Avoid a general diff library or protocol redesign. Add a focused composition test, a real-key whole-client journey, and same-frame semantic evidence of both states. Exercise opening, toggling back and dismissal. Record the feature separately from the fixes.

## 3. Verify and return evidence

Rerun the five probes, original cases and new tests. Verify the real executable, including resize, pointer, paste and clean exit. Run the project's applicable checks and report the isolated results separately. Use a fresh evidence directory on repeat runs.

```sh
cargo fmt --manifest-path "$manifest" -- --check
cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
cargo build --locked --release --manifest-path "$manifest"
mkdir -p "$run/final"
INSPECTOR_STRESS="$run/load.json" INSPECTOR_EVIDENCE="$run/final" \
  cargo test --locked --release --manifest-path "$manifest" -- --include-ignored --test-threads=1
python3 -B "$kit/probe.py" .
program="$CARGO_TARGET_DIR/release/inspector"
env -u NO_COLOR python3 -B "$kit/tools/capture.py" --program "$program" --out "$run/gallery"
env -u NO_COLOR python3 -B "$kit/tools/capture.py" --comparison --program "$program" --out "$run/compare"
```

Use Microsoft tui-test 0.1.2, Alacritty and the supplied profile. Use the driver directly. It checks the direct child's status after exit. The original 24 frames retain their input sequence. The two comparison frames require visible `12/24`, `default` and `accept-edits` at 60×18 dark and 96×28 light. Review the actual output. If platform tools or network access prevent a check, record the exact limitation and finish all independent work. For missing PTY captures, supply headless cell and semantic evidence clearly labeled as such. Keep such cases open.

Write **experiments/inspector/ROUND-2.md** with enough evidence for someone without your workspace. Include the five before/after outcomes, first failures, root causes and fixes, feature behavior, verified commands, versions, counts and remaining gaps. Include concise sanitized excerpts of the semantic changes and rendered results. Link the two new comparison captures and four 96×28 dark gallery samples when available. Prefer durable task artifacts. If those are unavailable, include these six small synthetic frames in a separate evidence commit under `experiments/inspector/review-round-2/` if supported. Keep full raw logs, private test canaries, terminal dumps, generated stress data and binaries out of the PR. Report deliberate visual changes separately. Do not manufacture or auto-approve screenshots.

For **fixes** and **feature** separately give elapsed time, changed modules, production/test/adapter lines added and deleted, tests repaired, new helpers and dependencies, and the hardest failure to diagnose. Use `git diff --numstat` or equivalent physical line counts. Exclude packet preparation, reports and generated evidence from application counts. Identify framework facilities used, application-owned behavior, workarounds and what would make the next similar change easier. Keep this a draft evaluation. The final selection belongs to the independent reviewer.
