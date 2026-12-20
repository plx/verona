# Review notes: verona-log-macros

Apply the [root checklist](../../REVIEW.md) first.

- Does the parser require one literal, account for every brace and
  reject implicit captures, unused names, collisions and dynamic counts?
- Does shorthand produce the same request as an explicit binding?
  Check single identifiers, ordinary qualified macros and nested modifiers.
- Can a reason enter generated code or a hidden value enter a numeric
  formatter? Check every occurrence even if the first one is plain.
- Do generated paths survive renamed dependencies and shadowed local names?
  Check a borrowed temporary, a generic function, an inactive site and
  evaluation order with side effects.
- Do the derive and view emit the same checked child writes?
  Try private field types, two independent lifetimes, skipped generics,
  associated types and an unloggable foreign payload. Verify that
  transparent declarations inherit the inner policy exactly once.
- Does each negative consumer fail at the intended span for the right
  reason in both check and build? Exercise its positive neighbor too.
- Do explicit and default targets pass through the same constant check?
  Try a disabled generic site, metadata syntax, raw identifiers and
  collisions between slots and fields.
- Do initial span fields and typed late declarations share names and
  rules? Try a raw identifier, a duplicate, an inferred type, a missing
  reason and an invalid setter in an inactive branch. Ensure the parent
  expression runs once before field-aware filtering.
- Does filtering see the complete native field set before any expression
  executes? Check one delivery with a scoped subscriber, one with a log
  bridge, and the plain logger's enabled check. Compare file, line, level
  and target at the first observer.
