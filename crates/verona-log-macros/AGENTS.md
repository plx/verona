# Agent notes: verona-log-macros

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Parse templates in `crates/verona-log-macros/src/template.rs` and
  bindings in `crates/verona-log-macros/src/binding.rs`. Keep runtime
  privacy decisions in `verona-log`. Never depend back on the facade.

## Rules

- Preserve the facade token from the calling macro and use absolute
  standard library paths. Give generated locals mixed-site hygiene.
- Parse one decoded literal completely. Generate only validated numeric
  directives. Keep reason literals out of the expansion.
- Borrow expressions once in binding order. Check every use of a binding
  against its approved projection, including in disabled branches.

## Tests

- `cargo test -p verona-log-macros -p verona-log`
- `cargo clippy -p verona-log-macros --all-targets -- -D warnings`
- Exercise the renamed consumer in `crates/verona-log/tests/ui` for
  diagnostics and expansion behavior through the facade.

See also [REVIEW.md](REVIEW.md) and [GLOSSARY.md](GLOSSARY.md).
