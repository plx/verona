# Terminal inspector

Run `verona tui -C DIR` in a terminal on macOS or Linux. Omit `-C DIR` to
use the current directory. Opening the inspector is offline. It starts no
provider or credential helper and leaves project trust unchanged.

## Open a recording

**Sessions** (`s`) lists the current project's recordings by last use.
Select a row by clicking it or moving with ↑ and ↓. Use `/` to filter by
title, status or session ID. Press Enter or click **Open** for the recorded
summary. Press Esc to go back and `r` to refresh. You can also start at the
summary with `verona tui -C DIR --session ID`.

Opening reads the journal without starting a writer, even when a different
process owns it. The summary shows activity at one observed journal head.
The project label shows only the 16 hex digits at the end of the project
ID because its prefix can contain private text from the Git origin URL.
A sealed session keeps its history. Unfinished files have no committed
events. If a journal is unreadable, its last use is unknown, so the first
visible row may not be the newest. You can still open a readable session
by ID even if the catalog cannot be listed.

## Find an inspection command

Press `g` for **Guide**. To find the command that shows the outcome of a
scope, type `/scope` and press Enter. The right pane shows
`verona inspect scopes` and explains what it reads. Choosing a topic never
runs the example. Press Esc to clear the filter.

## Move around

The brackets mark the active tab, `▸` marks the focused pane and `›` marks
the selected item. Click a row to select it, or a pane to give it focus.

| Key | Action |
| --- | --- |
| ↑ / ↓ or wheel | Move through the list or scroll the details |
| Page Up / Page Down | Move a page |
| Home / End | Go to the beginning or end |
| Tab or Shift-Tab | Switch focus between the list and details |
| `/` | Edit a filter on the visible labels. Enter applies it and Esc cancels the edit |
| `?` or F1 | Show help. Close it with Esc before using the underlying controls |
| `t` | Switch between dark and light colors |
| `q` | Quit from the main screen |

A paste goes into the active editor as text. Pasting a newline never acts
like pressing Enter. A smaller window hides the controls until it reaches
60 columns and 18 rows again. The selection survives resizing.

## Check a layout

The tests use the same input and draw functions as the terminal. They
inspect the visible controls and their bounds after each successful draw.
This is an internal testing interface. Screen-reader support at the
operating system level has not been verified.

To capture synthetic examples with [Microsoft tui-test](https://github.com/microsoft/tui-test)
0.1.2 and JetBrains Mono, choose a fresh output directory and run the
following from the repository root.

```sh
cargo build --locked -p verona-cli
python3 -B crates/verona-cli/tests/run/tui/gallery.py \
  --program "${CARGO_TARGET_DIR:-target}/debug/verona" --out target/guide-review
```

The driver opens a temporary project with a private home, selects
**Scope outcomes**, checks that closing help restores the same visible
cells and verifies the exit status. Review the images before sharing them.
The command never updates checked-in captures.

### Synthetic examples

These captures show the same selection in the initial Guide layout.
[Keyboard help](testing/tui/help-96x28-light.png) covers the controls
until you dismiss it.

| Terminal | Dark | Light |
| --- | --- | --- |
| 60 × 18 | [Guide](testing/tui/guide-60x18-dark.png) | [Guide](testing/tui/guide-60x18-light.png) |
| 96 × 28 | [Guide](testing/tui/guide-96x28-dark.png) | [Guide](testing/tui/guide-96x28-light.png) |
| 140 × 42 | [Guide](testing/tui/guide-140x42-dark.png) | [Guide](testing/tui/guide-140x42-light.png) |
