# Review notes: verona-log

Apply the [root checklist](../../REVIEW.md) first.

- Which information can an implementation reveal, including structure,
  lengths and equality? Check each representation against the type's
  declared policy. Keep credentials and raw content out of `Loggable`.
- Can a caller change policy through a reference, alias, generic parameter
  or transparent wrapper? Check the effective policy, including a hidden
  strategy on a public value. A reason never grants a missing capability.
- Does the compiler reject a forbidden request even with logging disabled?
  Check a compiling neighbor for each failure. Compare both axes against
  the written rules across all 1,296 cases, including invalid defaults.
- Can callers construct a writer, read partial output or inspect the value
  while masking it? A placeholder must be constant across instances.
  Correlation needs a stable domain and an unambiguous component order.
