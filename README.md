# verona
Verona will be a novel coding agent harness.

## Layout

Verona is a Cargo workspace. Crates live under `crates/`:

- `verona-core`: the headless core engine (placeholder for now).

## Development

Rust comes from rustup; `rust-toolchain.toml` selects the stable toolchain with
`rustfmt` and `clippy`. The other tools are listed in `mise.toml`:

```sh
mise install   # hk, just, actionlint, typos
just hooks     # install the hk pre-commit and pre-push hooks
```

Common commands (run `just` for the full list):

| Command        | What it does                                         |
| -------------- | ---------------------------------------------------- |
| `just build`   | Build every crate                                    |
| `just test`    | Run the test suite                                   |
| `just clippy`  | Run clippy with warnings as errors                   |
| `just fmt`     | Format all Rust code                                 |
| `just ci`      | Run what CI runs: fmt check, clippy, tests, docs     |
| `just ready`   | Format, apply clippy fixes, then run `just ci`       |
| `just lint`    | Run every hk check against all files                 |

### Git hooks

Hooks are managed by [hk](https://hk.jdx.dev) and configured in `hk.pkl`.

- **pre-commit** fixes staged files in place (rustfmt, clippy autofixes,
  trailing whitespace, final newlines, line endings) and fails on anything it
  cannot fix: remaining clippy warnings, typos, merge-conflict markers, large
  files, and `actionlint` errors in workflows.
- **pre-push** runs `cargo fmt --check`, clippy with `-D warnings`, and the
  full test suite.

CI runs the same `hk check --all` alongside separate fmt, clippy, test (Linux
and macOS), docs, and MSRV jobs.
