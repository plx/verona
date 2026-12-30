# Agent notes: verona-log-macros

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Parse templates in `crates/verona-log-macros/src/template.rs` and
  bindings in `crates/verona-log-macros/src/binding.rs`. Keep runtime
  privacy decisions in `verona-log`. Never depend back on the facade.
- Keep `Site`, target parsing, field checks and backend expansion in
  `crates/verona-log-macros/src/emit.rs`. Use the same `Message` and
  `Binding` for rendering and emission.
- Share the structural writer in `crates/verona-log-macros/src/derive/body.rs`
  between derives and borrowed views. Keep forwarding in
  `crates/verona-log-macros/src/transparent.rs`.

## Rules

- Preserve the facade token from the calling macro and use absolute
  standard library paths. Give generated locals mixed-site hygiene.
- Resolve the derive's facade with `proc_macro_crate`. Check each
  included field's exact type. Omit skipped fields from output and
  bounds. Reserve a child before any extraction.
- Parse one decoded literal completely. Generate only validated numeric
  directives. Keep reason literals out of the expansion.
- Borrow expressions once in binding order. Check every use of a binding
  against its approved projection, including in disabled branches.
- Check each target in an anonymous constant item through the facade's
  `check_target`. Inline constants can escape checking in unused generics.
- Pass projections as field expressions to one native tracing event.
  Use literal keys and qualified calls. For plain text logs, give
  `log_enabled!` and `log!` the same target and level.
- Parse span fields in `crates/verona-log-macros/src/emit/span.rs`.
  Share one key space with late fields and reuse each binding's
  projection. Create explicit children inside the parent's dispatch.

## Tests

- `bazel test //crates/verona-log-macros/... //crates/verona-log/...`
- `bazel build --config=lint //crates/verona-log-macros/...`
- Exercise the renamed consumer in `crates/verona-log/tests/ui` for
  diagnostics and expansion behavior through the facade. Bazel leaves it
  out: `cargo test -p verona-log --test ui --all-features`.

See also [REVIEW.md](REVIEW.md) and [GLOSSARY.md](GLOSSARY.md).
