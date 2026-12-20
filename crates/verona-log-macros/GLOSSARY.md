# Glossary: verona-log-macros

See [logging](../../GLOSSARY.md#logging) for the shared vocabulary and
[privacy rules](../verona-log/GLOSSARY.md#terms) for policy terms.

## Terms

- A **binding** names one expression and the request applied to it.
  A bare identifier supplies both the name and the expression.
- A **modifier** selects visibility or fallback in the enclosing macro.
  It has no independent expansion.
- A **slot** is a named occurrence in the decoded template. Several
  slots may present the same binding's single projection.
- A **numeric directive** follows a slot name and a colon. It chooses
  the presentation of a visible number. Replacements keep their spelling.
- A **structured field** is a separate binding after the semicolon.
  Its key is the identifier without any raw prefix. The native tracing
  event carries its approved projection alongside the completed `message`.
- A **borrowed view** (`log_view!`) holds one shared reference and
  generates a public structure from named extractions. Each extraction
  is a binding checked under its own policy.
- A **late declaration** (`key: Type`) reserves an empty span field.
  The generated [setter](../verona-log/GLOSSARY.md#terms) is bound to
  that key, type and policy. A modifier can enclose the type.
- A **callsite** (`Site`) specifies the target and fixed level. The default
  target is the module containing the invocation.
