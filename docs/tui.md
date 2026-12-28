# Terminal inspector

Run `verona tui -C DIR` in a terminal on macOS or Linux. Omit `-C DIR` to
use the current directory. Opening the inspector is offline. It starts no
provider or credential helper and leaves project trust unchanged.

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

## Preview a package command

Start with the [two-field review example](../crates/verona-commands/README.md#preview-a-package-command).
Enable its package directory explicitly, relative to the project configuration
root. Press `p` for **Preview**.

```sh
verona tui -C DIR --packages .verona/packages
```

Verona checks [project read permissions and visibility](configuration.md#native-package-discovery)
before listing available public commands. The `review` row names
`@workspace//review:command`. Other public command exports use their full
labels. Ordinary slash commands stay in `verona commands list`. Without
`--packages`, Preview searches no directories.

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
| Ctrl+U, Ctrl+O, Ctrl+N | Clear to empty text, omit the field or set JSON null. Suggestions supply no value |
| F2 | Switch between individual fields and the exact JSON object. Use JSON for numbers, arrays and other typed values |
| F3 | Change the requested placement. It must match the declaration |
| Enter | Recheck the package and preview the current draft |
| Esc | Return from the checked preview to editing, or discard the draft |

With F2, press Ctrl+U and paste `{"path":"src/retry.rs","depth":"quick"}`.
Even a multiline paste waits for Enter. The same 1 MiB limit and unique-key
rule apply to [headless preview](../crates/verona-commands/README.md#preview-a-package-command).
Use the arrow keys to scroll a checked preview. The inspector shortens long
lines and shows up to 128 lines each of the goal and prompt. Use headless
preview for full output.

If the revision changes, discard the draft and press `p` to reload before
selecting again. Drafts and previews stay local. They open no session,
activate no manuals, grant no permissions and run no tools.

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
