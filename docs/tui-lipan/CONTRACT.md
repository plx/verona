# Inspector · baseline behavior

Reference excerpt from evaluation 1.0. The [round-two assignment](ROUND-2.md) defines the additional work and delivery.

### Boundaries

Ship one runnable experimental binary per candidate. It opens a single offline bundle, starts in **Settings**, and also offers **Resolved** and **Journal** views of one session. An inspector shows **Recorded settings** for the chosen moment. The three views share a shell, navigation conventions and theme. Preserve each view’s place while moving between them.

**No** model calls, prompt composer, streaming chat, approval decisions, executing or configuring tools, hook or skill behavior, editing, live tail, session resume, restore, configuration writes or general session management. Reading yesterday’s session must never cause it to run. The only editable text is transient navigation input. No design work on a replacement client protocol.

The supplied JSON is a synthetic, versioned **presentation fixture**. It contains structured facts and lists of active entries, never pre-rendered screens. This trial measures how the UI handles those facts. It does not certify production ingestion. Do not infer fresh Verona semantics from event names or reimplement its reducer.

## 1 · What the reviewer operates

### Settings

Browse all 20 built-in sections from the supplied registry plus discovered custom sections. Keep empty sections discoverable and explain that no values were supplied. The registry describes ownership and scope. It is not a complete schema for every key or default.

- Show the selected profile, checkout trust, section name, owner and authority. Group leaves by section. Allow a quick jump to a section and a global search across keys, section names and safe displayed values. A quoted key segment containing a period belongs together. Treat an array as one leaf.
- A key detail shows the full path, type, **merged** value and winning source, earlier sources in the supplied order, **applied** value and its authority, and an explanation when they differ. Do not invent old values for earlier sources. Distinguish absent, unknown, redacted, disallowed and ordinary false or zero.
- Diagnostics are browsable and link to the relevant key even under a conflicting filter. Show the affected source and reason. Back restores the previous search, selection and scroll anchor. Display diagnostic text as data.
- A section’s scope is a hint. The supplied per-key result is authoritative. For example, `lsp.tools` obeys a host-only rule within a broader section. A profile changes precedence inside its layer. It cannot turn a checkout value into a host value.
- This is a snapshot of a checkout. Browsing an older event never changes these values. Always identify the source as **Checkout**. No editor, watcher or validation engine is required.

### Resolved

Show the conversation and working context **through committed event N, inclusive**. Start at head H. Display `N/H`, whether the view is historical, the current context revision, the open scope/attempt path and the ordered active entries. Use a short, readable summary for tool activity. Titles, role, status and expanded bodies must be available without reading JSON. At a past position, avoid titles, results or status derived from later events.

Show each logical operation once in its then-current state. Removed entries disappear from this view but remain in the journal. A summary can replace earlier material. Never fill old cards using the final result. Show a plain explanation for an empty prefix and an explicit unavailable-state message for an unreadable prefix.

Expand an entry to inspect multi-line content and source event numbers. Jump to the latest contributing event, with all earlier references visible in the detail. Returning from the cross-link restores the original card and viewport. Keep a surviving selection by identity across time. If it disappears, choose the nearest preceding surviving entry, otherwise the first available entry. Never silently transfer focus to an unrelated row by index.

### Journal

Display **every supplied durable envelope**, in sequence order, including internal records, records with no client projection, and unknown versions. List sequence, kind and summary. Detail exposes the time, schema version, safe body, client projection if any and source links to active entries when present. Preserve complete content via wrapping or scrolling. For an unknown version show safe envelope metadata and an explicit unsupported marker. Do not interpret the payload.

The **highlighted journal row** and the **position used for reconstruction** are distinct. Browsing, searching or inspecting a row leaves the chosen N alone. Show both when they differ. Applying the highlighted row changes N and opens Resolved. Journal always offers the complete history, including rows after N, with the chosen boundary marked. An active filter hides rows only in that list. Stepping through time includes filtered-out and internal events.

### Recorded settings

From either session view, inspect the role, explicit model override if present, effective permission mode and ordered layer references at N. Link a reference to its applying journal row. A missing early value is “not recorded yet.” A read error is “unavailable.” Do not fill either from the current checkout. Keep the position visible. On close, restore the originating view’s focus. Discard a late response if it no longer matches the selected position and current request.

## 2 · Interaction contract

Keep key hints discoverable and make the whole trial keyboard-operable. The bindings below are common so one operator and one external driver can exercise both. Extra aliases are fine. No global shortcut may fire while text input owns the key.

| Input | Required behavior |
| --- | --- |
| `1`, `2`, `3` | Open Settings, Resolved, Journal. On the first Journal visit, or after applying a new position elsewhere, select N. Otherwise preserve the browsed row. |
| Arrows, Home, End, Page Up/Down | Move through the focused list or scroll the focused detail. Left/right may collapse or expand groups. Up/down must reach every selectable item. |
| Tab, Shift+Tab | Cycle visible interactive regions. Keep focus in a modal until dismissed. |
| `/`, text, Enter | Filter the current view. Match case-insensitive literal substrings. Search globally within Settings, active cards within Resolved, and the entire log within Journal. Enter accepts and focuses the first match, without opening it. |
| Enter | Open selected setting or card detail. In Journal apply the selected event and open Resolved. In Diagnostics follow the selected key. |
| Space | Inspect the highlighted journal event without applying it. |
| `g`, digits, Enter | In either session view, go to an exact sequence and open Resolved. Reject zero, overflow, non-numbers and values past head inline. Leave the last valid position unchanged. |
| `[` and `]`, `h` | Previous or next committed event, or return to head. Keep the current session view. At the ends stay put. In Journal clear any filter that hides the target. |
| `d`, `i`, `o` | Settings diagnostics, recorded session settings, or jump from a detail to its selected origin in Journal. |
| Esc | Cancel input first, then dismiss the top layer or return from a link, then clear an applied filter. One action per press. Never quit at the root. |
| `?`, `t`, `q` | Help overlay, cycle themes in place, clean quit. In a modal, allow only actions belonging to that modal and dismissal. |
| Pointer | Clicking a list row selects it. Scroll the region under the pointer with the wheel. Test one clickable navigation control and prove overlays block covered controls. No drag support required. |

A settings search followed by Enter twice opens the matching key. A closed detail returns to list focus, including in a split layout. Show an explicit zero-match state. Cancelling the edit or clearing a search restores the previously valid selection and anchor. Editing a filter may use ordinary printable text, Backspace and bracketed paste. A pasted newline must never submit a command.

### Geometry and visual quality

The interface should read like an inspection tool. Let content occupy the available cells. Use alignment and typography to distinguish source, value, time, role, status and selection. Preserve whitespace in multi-line results. Long identifiers may wrap or truncate in lists if full values are accessible in detail. Keep keyboard focus distinct from selection, and use a marker or wording in addition to color.

| Grid | Usability target |
| --- | --- |
| 60 × 18 | One primary task at a time. Drill into detail and return. No required action or historical indicator is lost. |
| 96 × 28 | Browse and inspect together where useful. Keep context while moving the selection. |
| 140 × 42 | Give long content room. Expose provenance, scope or event context without needless navigation. |
| 38 × 9 | Graceful compact fallback or a clear resize message. Remain quit-capable and recover the previous state when enlarged. |

Layouts, pane divisions and styling are design choices. A resize changes the live instance. Preserve selection, N, the query, the open layer and a logical scroll anchor. Check transitions in both directions. An anchor identifies content, such as a card and source-line offset, rather than a fixed terminal row.

## 3 · Shared inputs and expected results

Launch a candidate with `PROGRAM --data PATH --themes PATH --theme dark`. Substitute `light` for the second palette. Use the terminal’s actual dimensions. Resolve files only from explicit arguments. No global configuration discovery. Preserve the ability to accept another bundle of the same shape, including changed names, reordered keys and different IDs.

**Data contract.** `inputs/gate.json` is the normative example for `format = 1`. Display the supplied public fields after escaping controls. Support unfamiliar IDs and sparse state changes. Keep fixture parsing independent from layout and input routing.

| Field | Meaning |
| --- | --- |
| `checkout.sections` | Registry order, owner and broad scope. Append additional sections in lexical order. |
| `checkout.settings` | Stable ID, canonical display key, type, safe display strings or null, merged source, earlier sources, usage status, applied value and source. Keep the array order within each group. |
| `checkout.diagnostics` | Ordered messages with a target setting ID. |
| `session` | Null for no session. Otherwise ID, title, head, journal, cards and states. Use the stable ID when identifying historical views. |
| `journal` | One row per sequence. The optional `client` label identifies a projection. Null is a valid internal fact. |
| `cards` | Content indexed by ID, including source sequences. A card is visible in Resolved only if its ID is present in the chosen state. |
| `states` | Sorted complete snapshots of the fields in this trial. Choose the last `from ≤ N`. It applies until the next snapshot. A record with `error` replaces the state, never silently fall back. |
| `private` | Synthetic canary. Drop at decode, before creating any search index, debug representation, accessible label or rendered output. Never expose it, even in a raw event view. |

These bundles are deliberately smaller than a Verona journal. Display every event in the selected bundle, even when no card changes. This representation of the active context is a product choice. A future full client may also offer the separate durable client transcript.

Escape terminal controls and bidirectional overrides visibly, including in errors and diagnostics. Preserve ordinary Unicode, combining marks and intentional line breaks. Do not accept arbitrary ANSI or hyperlinks from content. Use only synthetic fixtures in review artifacts. Test searching for the common private sentinel prefix. It must return zero. Do not include the search input itself in shared screenshots from that test.

### Shared acceptance cases

Run the following in both implementations. Check outcomes through production event routing and the rendered interface. Report by ID with evidence. An exact pixel match between candidates is never the goal.

| ID | Exercise | Pass condition |
| --- | --- | --- |
| C1 | Search `budgets.session.tokens` in Settings. Open it. | Merged `5` from project, applied `50000` from user, host-only explanation. The earlier user source is present. |
| C2 | Inspect effort, mode, `lsp.tools` and `checks.after_edit`. | Profile `careful` supplies `high` from personal. Mode shows flags and five earlier sources. LSP’s merged true becomes false. The checkout check is blocked and never run. |
| C3 | Search `audit.east`, try zero matches, then visit D1 from Diagnostics under a conflicting filter. | One quoted role key. The typo `permissions.denny` is reachable. Back restores query, identity and scroll. No filter keystroke changes mode or quits. |
| C4 | Inspect `credentials.openai.env` and `lab."release.notes".heading`. | Credential is marked redacted. Control and direction markers are visible as escapes. No canary, injected styling, broken wide cell or detached combining mark. |
| H1 | Start Resolved at head. Compare #10 and #11. | Head 24 has request, summary and final card. At #10 the read is in progress. At #11 it has a result. No future success text appears in the old state, its search or its semantic tree. |
| H2 | Step #11 → #12 → #13 → #14 with recorded settings checks. | Same three active cards. Modes are `default`, `accept-edits`, `plan`, `plan`. #12 adds a layer with no client row. #14 retains the explicit choice. Checkout settings never change. |
| H3 | Go #14 → #15 → #14. Inspect the journal record. | `Review A1` stays open. `Entrance B1` changes to `Entrance B2` in one step. R2 becomes R3. No intermediate or stale combination. The journal row has no client projection. |
| H4 | Compare #19 and #20, follow the summary’s origin, then return to head. | The edit result is visible at #19. At #20 the active items are request and summary, with neither attempt open. The edit remains searchable in Journal. Origin selects #20. |
| H5 | Filter Journal to `config.applied`. Inspect, apply and clear. Try bad jumps. | Exactly #2, #3, #12, #14. Selection and inspection leave N unchanged. Applying #12 pins it. Stepping visits #13. Invalid input cannot alter N. |
| H6 | Open `gap.json` at #26, inspect #25, seek #24, then return to head. Open `empty.json`. | Unavailable at #25–26 with the log still readable. Unknown version 99 is identified. #24 recovers. No stale values at #26. Empty checkout and absent session remain usable. |
| U1 | In detail and in Help, resize through every grid and back. Change theme at list focus. | Preserve identity, anchor, focus and N. Covered regions cannot receive clicks or wheel/key input. Focus returns visibly after closing. |
| U2 | Queue a slow read for #11, select #15, deliver #15 then #11. | All current panels still show #15. The synchronous implementation may exercise this with a controlled test adapter. No sleeps. |
| U3 | Run the common screenshot tour, a real resize, one pointer selection and clean exit. | All landmarks occur on their respective screens. Terminal modes and cursor are restored on exit. |
| U4 | Load the generated 10,000-event case. Jump, search, scroll and return. | `Review batch 09990` is reachable. #9999 has 999 cards and #10000 has 1,000. The last event never appears prematurely in Resolved. |
