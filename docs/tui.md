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
A sealed session keeps its history. Unfinished files have no committed
events. If a journal is unreadable, its last use is unknown, so the first
visible row may not be the newest. You can still open a readable session
by ID even if the catalog cannot be listed.

## Browse the Journal

Open a summary and press `j` or click **Journal**. Each row is one committed
event, including internal events that do not appear in a conversation.
The right pane shows envelope metadata. Private payloads and unknown kind
names do not enter the list or filter.

Three positions have different jobs. **Highlight** is the row you are
looking at. **N** is the event applied to history views. **H** is the last
event observed when the session was opened or refreshed. N starts at H.

| Control | Action |
| --- | --- |
| ↑ / ↓, Page Up / Page Down, Home / End | Browse without changing N |
| `:` then a number and Enter | Highlight an exact event from 1 through H |
| `/` | Filter the current page by number or event kind. Page Up and Page Down search adjacent pages with the same filter |
| Enter or Tab | Focus the details |
| `a` | Apply the highlighted event and pin N |
| `[` / `]` | Apply the previous or next event |
| `r` | Read the latest head. A pinned N stays fixed |
| `f` | Follow H on refresh, or pin the current position again |
| Esc | Dismiss an edit, clear a filter, leave details or return to the calling view |

The Journal reads at most 96 events per page. If a neighboring row is
damaged, it retries the requested event alone. A jump to an earlier event
can still succeed when a later event is unreadable.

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

## Inspect recorded settings

Press `b` in Journal or click **Recorded**. The dialog reads the settings
after event **N**, even if you have highlighted a different event. The
overview shows the role, its explicit model override if present, and the
tool permission mode. Select a row to inspect approval modes, an override
for another role or a configuration layer. Each layer starts with its
event number, oldest first. The details omit the
configuration contents, external locations and unknown source fields.

Press `x` or click **Changes since previous event** to compare N−1 → N.
For example, a project layer can change the permission mode from
`default` to `accept-edits` without adding a message. The comparison covers
role, explicit model overrides, permission mode and layer references.
An absent override reads **none**. **Unchanged** means the values were
read and compared. Event 1 has no predecessor. If settings are unavailable,
close the dialog and try an earlier event with `[`.

Select a layer and press `o` or Enter to highlight its event in Journal.
N stays fixed. Press Esc to return to the layer, then Esc to close the
dialog. The recorded values and changes keep separate filters, selections
and scroll positions.
