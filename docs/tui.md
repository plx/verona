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

## Explain current checkout settings

Press `c` for **Checkout**, even in a project with no sessions. The first
visit reads the [configuration layers](configuration.md), selected profile
and trust decision for this checkout. This view stays fixed until you reopen
the inspector. To see the settings recorded in a session, use
`verona inspect settings` instead.

Type `/budgets.session.tokens` and press Enter. If the user file sets 50000
and the project sets 5, **Merged** shows 5 from the project. **Applied**
shows 50000 from the user file. Only the host can set a budget, even in a
trusted checkout. Earlier sources appear in order from lowest precedence
to highest. File locations use line and column numbers.

The browser shows the owner and authority of each registered section,
including empty ones. It lists arrays as a single key and keeps quoted
segments such as `roles."audit.east".model` together. Diagnostics indicate
when the list reaches 4096 rows or a key exceeds 1024 bytes.

Three settings show values when their types match. In addition to the
token budget, `lsp.tools` always comes from the host, while
`lsp.diagnostics.limit` can come from a trusted checkout. Other merged
values stay redacted. **Applied** is **unknown** for other keys or when
the owning reader fails.

Press `d` for **Diagnostics**. Select a warning or failed check and press
Enter to open its setting, even if the current filter hides it. Esc returns
to the same settings list, filter and selection. The checks run offline and
leave trust unchanged. A configuration that cannot load leaves the other
tabs available. Run `verona config validate` separately for more detail.
