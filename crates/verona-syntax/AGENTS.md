# Agent notes: verona-syntax

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shell-command parsing (`shell`, feature `bash`), source outlines
  (`outline`) and structural search and rewrite (`structural`, feature
  `structural`).
- Does not decide permissions: `verona-permissions` matches the
  `CommandLine` that `shell::parse` returns
  (`crates/verona-permissions/src/matcher.rs`).

## Rules

- Fail closed. `shell::parse` returns `Linear` only when every member is a
  literal program with literal arguments; anything else makes the whole
  line `Opaque`, which no allow rule matches. A construct parsed as
  `Linear` by mistake hides a command from the permission check.
- Never evaluate shell code, expand a variable or read the file system.
- Walk trees with an explicit stack, never recursion, so deep input
  cannot exhaust the Rust stack.
- Refuse, never apply, a rewrite plan (`Query::plan`) that does not parse
  before and after, names an uncaptured metavariable or exceeds a limit.
- Each grammar feature builds alone. `verona-permissions` and
  `verona-testkit` enable only `bash`, and `verona-tools-fs` only
  `structural`.

## Tests

- `crates/verona-syntax/tests/outlines.rs`; unit tests sit in
  `crates/verona-syntax/src/`.
- `bazel test //crates/verona-syntax/...`
- `bazel build --config=lint //crates/verona-syntax/...`
- Both commands also cover `bash`, `python`, `rust` and `structural` alone.
  Add a new feature to `variants` in `crates/verona-syntax/BUILD.bazel`.
- After a change to `crates/verona-syntax/src/shell.rs`, run
  `bazel test //crates/verona-testkit:parser_fuzz_shell_test`. Long fuzzing
  runs only in CI's "Parser fuzzing" workflow.

See also [REVIEW.md](REVIEW.md), [README.md](README.md).
