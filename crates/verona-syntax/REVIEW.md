# Review notes: verona-syntax

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-syntax`.

- `shell::parse` returns `Linear` only when every member has a literal
  program and literal arguments after quote removal. Anything else, such
  as an expansion, a substitution, a variable assignment, `&` or a
  redirect other than to `/dev/null` or between stdout and stderr, makes
  the whole line `Opaque`. No case leaves
  `any_unsupported_member_makes_the_entire_input_opaque` without a reason
  in the PR. `verona-permissions` lets no allow rule match an opaque line
  (`matches`, `crates/verona-permissions/src/matcher.rs`), so a construct
  parsed as `Linear` by mistake can hide a command from the permission
  check.
- The parsers never evaluate shell code, expand a variable or read the
  file system. Tree walks use an explicit stack (`parse_commands`,
  `Outline::parse`, `Outline::chunks`), and `Query::new` checks pattern
  depth with a cursor before ast-grep recurses, so deep or long input
  cannot exhaust the Rust stack.
- A change to `src/shell.rs` passes the parser fuzz job. `fuzz_shell`
  (`crates/verona-testkit/tests/parser_fuzz_shell.rs`) is a bolero test, so
  `cargo test --workspace`, and with it `just ci`, runs it over a small set
  of generated inputs. The coverage-guided run, on a pinned nightly, happens
  only in CI's "Parser fuzzing" workflow
  (`.github/workflows/parser-fuzz.yml`), so a passing `just ci` does not show
  that the fuzz job passes.
- Shell source reaches tree-sitter-bash only through `parse_tree`
  (`src/shell.rs`), which works around a crash in its scanner. #872 removes
  the workaround once upstream ships a fix.
- A structural rewrite plan (`Query::plan`, `src/structural.rs`) is
  refused, not applied, when the input or the output does not parse, a
  template names an uncaptured metavariable, or a limit is exceeded. Its
  ranges are ordered, non-overlapping byte ranges of the original input.
- Each grammar feature builds alone. `verona-permissions` and
  `verona-testkit` enable only `bash`, `verona-tools-fs` enables
  `structural`, and the README offers `python` alone. CI builds only the
  workspace, where features unify, so the PR says it ran
  `cargo check -p verona-syntax --no-default-features` with each feature.
