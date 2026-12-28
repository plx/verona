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
| `:` then a number and Enter | Highlight an exact event from 1 through H using up to 20 digits |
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

## Read the active context

Press `e` for **Resolved**. The entries appear in the order Verona could
use at N. The header names the selected revision and active attempt, if
any. A scope result stands in for the region that was folded. Tool
requests and results show the same operation ID and its status at N.

At the head, the first visit selects the latest model answer and shows
its text only when the stored message has the assistant role. A request
to correct an invalid answer appears as **Input**. Use `v` to view or hide
a selected entry's text. Text can be private. The inspector limits each
excerpt to 40 lines and 8 KiB, omits tool arguments and opaque blocks,
and refuses objects over 1 MiB.
Filters search the labels only. Press `o` to see the event that defined
the entry. Esc in the Journal returns to the same place in Resolved.
Visiting an origin leaves N unchanged. If you follow the head,
N can advance while the Journal keeps the source highlighted. Cancelling
a filter with Esc returns to the excerpt and line you were reading.

For example, after the [meeting-note command](user-guide.md#try-a-session-without-a-provider-key), open the
recording. Pick the scope result to read the outcome. To see the earlier
note, open Journal, highlight the context transition after the read,
press `a` to apply it and return to Resolved with `e`. Select **Tool
result** and press `v`. The saved observation can still say “north gate”
when the file on disk now says “west gate”. Browsing never repeats the edit.

Use `r` in Resolved to reload the same position. To check for later
commits, refresh in Journal. While N is pinned, a new head updates H
without replacing the detail you are reading. When the path changes, a
surviving selection stays selected. Otherwise the nearest surviving
predecessor takes its place, or the first available entry if none survived.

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

When you quit, the inspector waits for outstanding background reads to finish.
It restores the terminal before reporting a cleanup failure.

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
