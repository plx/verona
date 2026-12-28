# Terminal inspector

Run `verona tui -C DIR` in a terminal on macOS or Linux. Omit `-C DIR` to
use the current directory. Opening the inspector is offline. It starts no
provider or credential helper and leaves project trust unchanged.

| To do this | Start here |
| --- | --- |
| Find a recording and pick an event | [Sessions](#open-a-recording) (`s`), then [Journal](#browse-the-journal) (`j`) |
| Read an answer or inspect the saved model input | [Resolved](#read-the-active-context) (`e`), then [Requests](#inspect-a-recorded-request) (`i`) |
| Read recorded or current settings | [Recorded](#inspect-recorded-settings) (`b`), [Checkout](#explain-current-checkout-settings) (`c`) |
| Check a package command without running it | [Preview](#preview-a-package-command) (`p`) |
| Work with a provider | [Start](#start-a-live-session) (`n`) or [Resume](#resume-a-recording) (`R`) |

Press `?` for [keyboard help](#move-around) or `g` to
[find an inspection command](#find-an-inspection-command).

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

## Inspect a recorded request

In **Resolved**, press `i` for **Requests**. The list includes invocations
from work that has since folded into a scope result. It opens on the
selected entry's invocation when linked. Otherwise it starts on the last
request by preparation position. Use `/` to find an invocation ID.
With N pinned, a new dispatch leaves the inspected request unchanged.
When following the head, the list refreshes and keeps your filter.
Press `r` to reload the selected request.

The header shows the evidence recorded through **N**. Preparation, intent
to dispatch and a dispatch attempt each leave receipt unconfirmed. A
provider acknowledgment or a response confirms receipt. A later failure
or unknown outcome can still have confirmed receipt. The details show the
saved model, the last event available during preparation and recorded
sources. The first 12 sources are shown. Entry and event references name
their session, which can be an earlier recording. Press `o` to highlight
the event that defined the input revision in Journal. This leaves N unchanged.
Esc returns to the same invocation. If its status changed while you were
in Journal, Requests clears a filter that would hide it.

Use **Private input** (plain `v`) only where you can safely display prompts,
tool results and other session data. Ctrl-V and Alt-V do not reveal text
in Requests or Resolved. This view reads the original stored body,
starting with the last 4 KiB page. Press End for the final lines. Use
`[` and `]` for adjacent pages. UTF-8 text keeps its original spelling with
terminal controls escaped. Binary input has no text view. Press `v` again
to hide the input. The filter searches only the labels. Private source
maps and retained execution results stay out of this view.

For example, in the [meeting-note recording](user-guide.md#try-a-session-without-a-provider-key),
filter for the invocation ID printed with the example and open its private
input. The saved observation still says north gate after the file changes
to west gate. A context preview estimates a possible next request at the
head. It cannot reconstruct this earlier input.

## Inspect recorded settings

Press `b` in Journal or Resolved, or click **Recorded**. The dialog reads
the settings after event **N**, even if you highlighted a different event.
Pin N to keep that snapshot while a live session advances. Following the
head refreshes the comparison and keeps your filter.

The overview shows the role, its explicit model override if present, and the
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
Opening the event leaves N unchanged. If you are following the head, new
events advance N while the layer's event stays highlighted. Press Esc to
return to settings, then Esc to close the dialog. If you opened the layer
during a Journal refresh, the refresh resumes when you return. The recorded
values and changes keep separate filters, selections and scroll positions.

## Explain current checkout settings

Press `c` for **Checkout**, even in a project with no sessions. The first
visit reads the [configuration layers](configuration.md), selected profile
and trust decision for this checkout. Live session overrides from `-c`
do not change this view. Reopen the inspector to pick up changes to the
configuration files. For settings recorded in a session,
press `b` in Journal or Resolved, or run `verona inspect settings`.

You can start filtering while Checkout loads. Type `/budgets.session.tokens`
and press Enter. If the user file sets 50000 and the project sets 5,
**Merged** shows 5 from the project. **Applied** shows 50000 from the user
file. Only the host can set a budget, even in a trusted checkout. Earlier
sources appear in order from lowest precedence to highest. File locations
use line and column numbers. If the project replaces the whole
`budgets.session` table with a number, **Merged** says **masked by project**
and **Applied** still shows the host limit.

The browser shows the owner and authority of each registered section,
including empty ones. It lists arrays as a single key and keeps quoted
segments such as `roles."audit.east".model` together. Diagnostics indicate
when the list reaches 4096 rows or a key exceeds 1024 bytes.
Within `[decision]`, the host alone sets `points`, `shadow`, `local`,
`subq` and `jev`. Project files can supply `rules`.

Three settings show values when their types match. In addition to the
token budget, `lsp.tools` always comes from the host, while
`lsp.diagnostics.limit` can come from a trusted checkout. Other merged
values stay redacted. **Applied** is **unknown** for other keys or when
the owning reader fails. A project cannot supply `lsp.tools` or
`instructions.external_imports` by putting a table at that key. A malformed
value can still fail validation.

Press `d` or click **Diagnostics**. Select a warning or failed check and
click **Open setting** or press Enter, even if the settings filter hides
that key. Esc or **Back to settings** restores the same list, filter and
selection. The checks run offline and leave trust unchanged. If the
configuration fails to load, the other tabs remain available. Run
`verona config validate` separately for more detail.

## Preview a package command

Start with the [two-field review example](../crates/verona-commands/README.md#preview-a-package-command).
Enable its package directory explicitly, relative to the project configuration
root. Press `p` for **Preview**.

```sh
verona tui -C DIR --packages .verona/packages
```

Verona checks [project read permissions and visibility](configuration.md#native-package-discovery)
before listing available public commands. Preview reads these rules from
the checkout configuration without the live session's `-c` overrides.
A public `:command` export uses the package name in the list. For example,
`review` names `@workspace//review:command`. Other public commands use
their full labels. Ordinary slash commands stay in `verona commands list`.
Without `--packages`, Preview searches no directories.

Select **review** and read its revision, placement, requested tools, role
and manual count. Press Enter to edit. Enter `src/retry.rs` for `path`,
press Tab and enter `fast` for `depth`. Press Enter to check the draft.
The message `choice at #/depth` points to the field to repair. Press
Ctrl+U, enter `quick` and press Enter again. The checked goal reads
“Review retries in src/retry.rs”. The command expands once, so braces in
a path stay literal.

| Key | In the draft |
| --- | --- |
| Tab or Shift-Tab | Move between fields. Typing supplies a string |
| Ctrl+U | Clear the current field to empty text, or clear the document in JSON mode |
| Ctrl+O or Ctrl+N | Omit the current field or set it to JSON null. A suggested value stays a hint |
| F2 | Switch between individual fields and the exact JSON object. Use JSON for numbers, arrays and other typed values |
| F3 | Change the requested placement. It must match the declaration |
| Enter | Recheck the package and preview the current draft |
| Esc | Return from the checked preview to editing, or discard the draft |

To try JSON, press Esc to leave the checked preview, then press F2
in the field editor. Press Ctrl+U and paste
`{"path":"src/retry.rs","depth":"quick"}`. Even a multiline paste waits
for Enter. If a check fails, the document stays editable. When the
message identifies a field such as `#/depth`, press F2 to edit that field.

The title shows the requested placement. If a live approval or question
covers the draft, press Ctrl-R or click **Decision closed** to return,
even after an interruption. The draft stays paused until then, so a late
answer cannot change it.

The editor and [headless preview](../crates/verona-commands/README.md#preview-a-package-command)
both require unique JSON keys and limit the document to 1 MiB.
Use the arrow keys to scroll a checked preview. The inspector shortens long
lines and shows up to 128 lines each of the goal and prompt. Use headless
preview for full output.

If the revision changes, discard the draft and press `p` to reload before
selecting again. Drafts and previews stay local. They open no session,
activate no manuals, grant no permissions and run no tools.

## Start a live session

Press `n` or click **Start**, then read the confirmation. Esc returns to
inspection. Enter opens one new session in this project, even if you were
reading an older recording. Opening can resolve credentials, create a
journal and start configured services and hooks. It uses the existing
checkout trust decision. It sends no prompt.

Review the project ID suffix, session ID, trust, role, requested model, permission
mode and session limits. Use Page Up and Page Down if the details span
more than one screen. Press `u` to revisit them while browsing.
A requested model is a starting choice. The Journal records each actual
dispatch, including fallback attempts. Use `--model`, `--permission-mode`
and repeated `-c KEY=VALUE` options to configure a new session. Use
`--log-file PATH` to collect diagnostics away from the screen.

During setup, Esc requests cancellation. A step already in progress may
need to finish. Verona waits for cleanup before offering another Start.
If a recording was created, it stays on disk. You can quit while a slow
credential helper runs. After a setup failure, check the configuration
and try again deliberately.

Press `l` to compose. Enter adds a line, Ctrl-S sends once, Tab lets you
browse with the draft intact and Esc discards the draft. A pasted newline
does not send. Only one prompt runs at a time. **Accepted** means the writer
received the prompt. Provisional text is replaced by recorded output.
Use Page Up and Page Down to read it. **Budget limit** means the session
or a scope reached a configured ceiling. A recorded answer can still be
visible when this happens. A pinned Journal position stays
fixed while the live head advances. Press `f` in Journal to catch up.

If you open a different recording, **Live elsewhere** marks the active
writer. Press `l` to check its session ID before sending. Tab returns to
the recording you were reading. Opening a recording never redirects a draft.
Reopening the active session from Sessions restores its pin or continues
following its head.

For each new approval or question, press Tab to enable its keyboard
shortcuts. With the mouse, select a response, then use **Click to confirm**
on the row above. This keeps a double-click on **Send** from approving a
new request. Editing a written answer clears the selection.

When an approval appears, review the tool, target and reason. Use Page Up
and Page Down for a long request. Ctrl-Y allows that request once and
Ctrl-N denies it. Enter has no default approval. If an approval timeout
is configured, expiry denies the request. Approving a plan can change the
session's permissions to **accept-edits**. After returning to the
inspector, press `u` for the current mode in **Live info**.

For a question, press the number beside a choice, or `t` to write an
answer if offered. Ctrl-S submits the written answer and Esc returns to
the choices. If time runs out, `ask_user` uses the
[configured default](configuration.md#structured-question-defaults),
normally option 1 after 30 seconds. A withdrawn request can no longer
be answered.

When **Decision closed** appears, press Ctrl-R or click that line to
return to the composer or inspector. From the composer, press Tab to
browse again. This applies after an answer, a timeout or an interrupt,
even if you never enabled the shortcuts. A late Tab and digit, Ctrl-S
or click on an old choice cannot edit a draft, send it or reveal a
private request.

Ctrl-C during a turn requests an interrupt. Wait for the recorded
outcome before sending again. An interrupt cannot undo a file edit or
another effect. If an outcome is unknown, check the journal and the
affected files or services before retrying.

Use Ctrl-Q in the composer or a decision, or `q` while browsing. When a
turn is active, Enter or Esc keeps you in the session. Press `i` to
interrupt and wait for cleanup before quitting. An idle Ctrl-C exits
with status 130. Quitting leaves the recording available for inspection.

### Try one read-only task

This trial is optional and can incur charges. Use a disposable directory
containing only a short, non-sensitive `meeting.txt`. Use an isolated
account or shell with one explicitly configured provider. Keep the Verona
home outside the project and start with tight [spending and time
limits](user-guide.md#set-spending-and-time-limits).

```sh
trial=$(mktemp -d)
mkdir "$trial/project"
printf '%s\n' 'Meet at the north gate.' > "$trial/project/meeting.txt"
export VERONA_HOME="$trial/verona"
cd "$trial/project"
verona tui --permission-mode plan -c budgets.session.iterations=3 \
  -c budgets.session.tokens=20000 -c budgets.session.elapsed_ms=180000
```

Confirm **Start**. Check that the mode is **plan** and the limits match.
Ask “Read meeting.txt and tell me which gate it names.” Check the answer,
quit and compare `verona inspect context` and `verona usage` with the
recording. Remove the provider credential from the trial environment
and reopen with `verona tui --session ID`. A single response can exceed
a token ceiling before the provider reports usage.

Use a separate disposable session in default mode to test denying an
edit and allowing a single edit. Stop if you see an unexpected change,
missing approval, duplicate submission or uncertain result. Check the
journal and the actual file before acting again.

## Resume a recording

Select a row in **Sessions** or open `verona tui --session ID`. Both
actions leave the recording read only. To continue it, press uppercase
`R` or click **Resume**. Check the project ID suffix and session ID. Esc cancels
and Enter requests the writer.

Resume continues at the **current head**. Another writer may have added
events since you opened the summary. A Journal pin stays in place for
inspection, even if you pinned the last event you saw. With no pin,
the view follows new events. Sending from the composer appends to the
same session at its head. To inspect the latest results, press `j`
and then `f` to follow. Resume never rewinds or forks a recording.

The session keeps its recorded model settings, permission mode, limits
and history. The `--model` and `--permission-mode` flags apply to Start
only. Verona rechecks the checkout, its current trust and the host's
credentials, services and execution rules. If the model is unavailable,
check `verona doctor` and the provider configuration. If another writer
owns the recording, leave its lock file in place. Return to inspection
with Esc. Sealed recordings remain available for reading.

Opening can record [recovery](user-guide.md#resume-after-a-writer-stops).
Review the counts at the recovered head before composing. A call
cancelled before dispatch never ran. An **unknown effect** means a
running tool may have changed something. An **unknown provider outcome**
means a request may have reached the provider. Check the journal and any
affected files or services before deciding what to do next. Resume sends
no prompt, repeats no call and restores no expired approval or question.
Use `l` to compose a new message when ready.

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

These captures show **Scope outcomes** selected in Guide.
[Keyboard help](testing/tui/help-96x28-light.png) covers the controls
until you dismiss it.

| Terminal | Dark | Light |
| --- | --- | --- |
| 60 × 18 | [Guide](testing/tui/guide-60x18-dark.png) | [Guide](testing/tui/guide-60x18-light.png) |
| 96 × 28 | [Guide](testing/tui/guide-96x28-dark.png) | [Guide](testing/tui/guide-96x28-light.png) |
| 140 × 42 | [Guide](testing/tui/guide-140x42-dark.png) | [Guide](testing/tui/guide-140x42-light.png) |
