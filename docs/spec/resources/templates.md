# MiniJinja profiles for commands and views

**Design proposal** · [Design index](README.md) · [Tracking issue #1571](https://github.com/plx/verona/issues/1571)

Use the strict [verona-prompt environment](../../../crates/verona-prompt/src/template.rs) and its existing template identities. Select the profile at the call site. A package cannot change profile by declaring a different output type. Only **command text** and **tool views** use these new profiles. Manuals, imported skill bodies, front matter, manifests, schemas, policy and launch arguments are always outside template evaluation.

| Profile | Closed context | Output and consequence of failure |
| --- | --- | --- |
| Command | `params` validated against the command's parameter schema. A legacy adapter supplies its own existing positional context. | Prompt and optional goal or criteria text. Reject the invocation before opening a scope. |
| View | `result` validated against the mode's success schema, host-built `invocation` and `presentation` | Model-facing text. Keep the result and use a bounded host fallback on failure. |

## Registration and rendering

Split static front matter with `FrontMatter::split` before parsing a body. The host resolves package references and checks kind and visibility. Register only declared templates. Parse once, check the selected profile and filters, and capture the source, dependencies, profile version and digest. Preserve `TemplateRef` and its existing serialized digest. Include changes to command metadata in the definition identity. The revision of a view also binds its context contract.

At render time the caller constructs and [validates the complete context](schemas.md). Pass plain data, with no live session, scope, clock, environment, network, credentials, file handles, tool dispatch or arbitrary code. Disable ambient loaders, dynamic includes and undeclared imports. Keep macros local in v1. No recursive evaluation of rendered text or values. A parameter containing `{{ secret }}` stays those characters.

Use strict undefined behavior. An optional property must be guarded with `is defined` before use. Set finite limits on template and context bytes, evaluation work, recursion and output bytes. Stop while rendering. A post-hoc substring alone cannot bound work. Reject a template when its required controls cannot be enforced. Pin whitespace behavior and filter versions in fixtures. Registration can catch syntax and missing filters. Successful parsing cannot prove that all schema-valid inputs will render.

## Small, deterministic conveniences

Reuse suitable built-ins. Start with joining and indentation, a stable JSON representation and two explicit text helpers where needed. `attr_escape` escapes ampersand, double quote and angle brackets for a double-quoted attribute. `fenced` chooses a backtick fence longer than any run in the body, at least three, with delimiters on separate lines. Keep raw source text available to the author. Line numbering, attribute maps, duration formatting and shared macro libraries can follow measured repetition.

A [view](views.md) may mix Markdown and XML-like delimiters. Neither the helper nor a file extension warrants XML validity. Delimiters never promote untrusted content to instructions, status, grants or scope proposals.

## Evidence and diagnostics

Failures identify the phase, profile, resource label and revision, line and column when available, and a safe field path. Omit context dumps and raw rendered text from diagnostics and logs. Keep the exact submitted text or its immutable reference for replay. Never run a newer template to reconstruct the old request.

Test both profiles with valid minimal and full fixtures, a missing optional value, a typo on an executed branch, an attempted cross-profile read, undeclared imports, a runaway expansion and delimiter collisions. Compare exact UTF-8 output including trailing newlines. Keep existing harness template snapshots unchanged. Include a negative test that loads a manual containing invalid Jinja syntax verbatim. A static checker and strict format validators can wait.
