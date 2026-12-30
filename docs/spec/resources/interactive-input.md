# Interactive command arguments and safe selection

**Post-MVP research** · [Design index](README.md) · [Tracking issue #1576](https://github.com/plx/verona/issues/1576)

Stage 7 asks whether clients can present the [command contract](commands.md) without inventing a second validation language. This is a design study. [#144](https://github.com/plx/verona/issues/144) owns frontend and toolkit selection. A headless caller must always be able to supply the same values.

## Trial interaction

Use the review example with `path` and `depth`. Add a revision parameter only in the [semantic type study](semantic-types.md). Evaluate the following flow on paper or with recorded exchanges before building a client.

1. List allowed command aliases and short descriptions. After selection, bind the command revision, caller policy and parameter schema. Explain placement and requested capabilities before submission.
2. Keep a local partial draft. Derive required fields, enum choices, hints and basic controls from the structural schema. Show a suggested default distinctly from an entered value. Allow text or JSON entry when a picker is absent. An omitted option and an explicit null remain different.
3. Request a bounded page of eligible suggestions only for a supported semantic type. Evaluate file, revision and resource selection in the intended environment with the same disclosure rules as invocation. Filter before ranking and counting. Support cancellation and ignore stale replies after the user changes the draft, worktree or command.
4. Map a structured diagnostic such as `/path` to the relevant field. Show safe alternatives and their provenance. Never turn a suggested normalization into a silent edit. If a branch moves, show the previously selected and current identities only where permitted. Require reselection when a pinned identity is unavailable.
5. Preview the resolved arguments and proposed action. Cancel without starting work. On submit send typed data through the same host validation, policy, rendering and entry path as a headless caller. A client preview cannot grant permission or assert that a choice is still valid.

## Evidence for a decision

Compare one successful and one corrected submission with their headless equivalents. Include an unsupported picker, a hidden nearby file, a renamed resource, an out-of-order completion, a changed contract and cancellation before submission. Check that private candidates cannot be inferred from counts or messages. Record round trips and correction steps. Recommend the minimum client-independent operations and a fallback, or defer further work. This study commits no TUI dependency, wire change or generated form system.

## Decision from the draft exercise [#1599](https://github.com/plx/verona/issues/1599)

Keep typed preview and explicit submission as the common path. Offer text
entry for every field and an exact JSON fallback. Defer a picker and generated
forms. The common error below is already expressible with the enum and a
field pointer. The [context study](semantic-types.md) found no evidence that
an extra environmental lookup would have improved the observed repairs.

### Two ways to submit one command

This is a paper exercise using the [two-field example](commands.md#example).
The [running experiment](../../testing/scoped-resources.md) used only `path`
and repaired the **outcome**. The draft exercise adds `depth` and corrects
an **input** before work begins. Descriptions below stand for interactions,
without specifying a message format.

Assume the client has already selected an eligible command and received
its contract. Count one request and its answer as one round trip. Both
clients opt into preview. Editing locally, reading a diagnostic and confirming
a preview are local actions. Approval of later tools is outside these counts.

| Step | Headless caller | Editable draft | Host response |
| --- | --- | --- | --- |
| Start | Prepare an object with two keys. | Enter `src/retry.rs`. Leave `depth` absent while editing. | No contact. A suggested `quick` has no value until selected. |
| Valid preview | Send the object below. | Select `quick` and preview the same object. | Show the resolved command, revision, proposed scope, requested capabilities and goal “Review retries in src/retry.rs”. No scope has opened. |
| Submit | Confirm and submit the typed object. | Confirm and submit the unchanged draft. | Recheck the caller, binding, parameters and policy. Enter once on acceptance. |

```json
{"path":"src/retry.rs","depth":"quick"}
```

Now begin with `{"path":"src/retry.rs","depth":"fast"}`. Each caller sends
one preview. The host identifies `/depth` and asks for an allowed value.
Both callers can read `quick` and `thorough` from the contract. Keep
`path`, replace `fast` with `quick`, preview again and explicitly submit.
The resulting JSON and requested authority are the same as in the valid
case. The example assumes no automatic grants.

A separate run of the
[four-file CLI example](../../../crates/verona-commands/README.md#preview-a-package-command)
in a temporary project confirmed the preview steps. The invalid choice
produced `choice at #/depth` without repeating the value. Correcting it
restored the exact JSON bytes of the valid preview. Spaces and literal
template braces in a path survived unchanged. Editing only the command
description changed the revision even though the goal and prompt stayed
the same.

The [engine test](../../../crates/verona-core/tests/engine_api/typed_commands.rs)
checks the other end of this flow. It submits a preview from a different
revision with an identical rendered prompt. The host refuses it without advancing
the journal. Run that case from the repository root.

```sh
bazel test //crates/verona-core:engine_api_test --test_arg=--exact \
    --test_arg=commands::typed_commands::denied_work_changes_nothing_and_a_plain_expansion_records_its_input_once
```

The counts below include the proposed draft and submission steps.

| Path | Headless round trips | Draft round trips | Corrections | Entries |
| --- | ---: | ---: | ---: | ---: |
| Valid | 2 | 2 | 0 | 1 |
| Bad enum, repaired after preview | 3 | 3 | 1 | 1 |
| Cancel after valid preview | 1 | 1 | 0 | 0 |

A local enum choice could avoid the rejected preview and save one trip.
A script with the same schema could do that too. Host validation remains
mandatory. Cancelling before any preview costs zero trips. Cancelling after
preview drops the draft and pending suggestions without invoking, loading
guidance or creating grants. Once submitted, stopping work belongs to the
existing session controls.

### Cases that change the answer

- **Missing picker.** Accept a literal path, including spaces, or the full
  JSON object. Preserve strings, numbers, absent keys and explicit nulls
  exactly. Parse input as data once. Never run a shell or substitute a
  suggested normalization. A failed preview leaves the text editable.
- **Stale completion.** Suppose a future eligible file lookup requests one
  page for `src/r` and then another for `src/re`. Display the second
  answer only if command identity, revision, target worktree, field and
  current draft still match. Drop the first answer even if it arrives
  last. Those two requests add at most two completed round trips and
  cannot change the selected value. Cancel pending work on an edit.
- **Hidden or inaccessible file.** A future lookup would have a host-side
  deadline and caps on entries examined, returned bytes and eligible
  results, for example ten names from one authorized directory. Filter
  before ordering or counting. Disclose no raw totals, hidden matches,
  unfiltered cursors or distinction between absent and protected candidates.
  On an incomplete search, fall back to text. Today a structurally valid
  path can pass preview and fail at the authorized read. A picker cannot
  make the later read succeed.
- **Changed contract or alias.** A preview bound to one revision cannot
  silently start another. If the review is renamed, the alias now points
  elsewhere or `quick` disappears, invalidate the old preview, reselect
  from visible commands and preview again. Keep unchanged fields only
  as untrusted draft text. Require an explicit choice for changed fields
  and a new confirmation. A stale submit has zero entries.
- **Moving target.** In the revision example from the context study,
  `HEAD~1` can advance between suggestion and use. Preserve the choice
  and the eligible pinned identity separately. A missing pin requires
  reselection. A command asking for a fresh resolution must disclose an
  eligible change before confirmation. Neither route reads the client's
  unrelated checkout.

The useful common operations are eligible command lookup, a checked
preview with field diagnostics and submission through the same entry
path. Reconsider optional completion only if measured lookup failures
justify the extra trips and disclosure review. Client choice stays with
[#144](https://github.com/plx/verona/issues/144).
