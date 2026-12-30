Closes #

<!--
Write "Part of #N" instead if this PR lands an earlier slice of the issue.
Then say what changed and why.
For new or moved shared behavior, cite the owner and paired regression
test or explain the intentional difference.

For a sliced issue, run `just review-issue N`. Account for each open
item with a landed PR and test, a linked deferral and its owner, or the
reason it stays open. Recheck the combined tree after rebasing and the
landed result on main before checking off the issue.
-->

## Moves outside the issue's files

None

<!--
List each edit outside the crates and files the issue names, and each
mechanical move of a definition to its canonical home. Leave "None" if
there are none.
-->

## Migrations

None

<!--
For an atomic move, confirm removal of the old path. For a staged move,
list each old path, replacement, remaining callers and retirement issue.
Remove the old definition with its last use. Identify any named public
compatibility exception and the clients it protects. Update the glossary
home and mirrors, keeping staged aliases out of the mirrors column.
-->

## Checklist

- [ ] For a [logging change](https://github.com/plx/verona/blob/main/docs/logging.md), identify what each observer learns, why it is safe and the test that proves it.
- [ ] `just ci` passes.
- [ ] `just lint` passes, if the PR changes Markdown or a workflow.
- [ ] The PR meets the [review checklist][review] and the `REVIEW.md` of
      each crate it changes, and says above why any item does not apply.

[review]: https://github.com/plx/verona/blob/main/REVIEW.md
