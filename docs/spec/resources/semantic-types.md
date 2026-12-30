# Contextual types and time of validation

**Post-MVP research** · [Design index](README.md) · [Tracking issue #1575](https://github.com/plx/verona/issues/1575)

Research question for stage 6. Can one small, host-owned set of contextual checks improve both tool repair and command input without changing recorded facts or disclosing inaccessible data? Stage 2 reserves metadata only. **No contextual validator runs in the first experiment.**

## Proposed boundary

The portable portion still describes a JSON value. The extension below is illustrative and has no enforcement semantics in the structural profile.

```json
{
  "type": "string",
  "minLength": 1,
  "x-verona": {
    "type": "filesystem.path",
    "relative_to": "repository.root",
    "kind": "file",
    "exists": true
  }
}
```

A later host could recognize selected `x-verona` types natively. If a package requires a type or capability that the host cannot honor, reject it explicitly. Provider projections can omit these annotations, with all required checks still performed locally. Revisit a formal vocabulary only after multiple real consumers need it.

| Step | Question | Evidence |
| --- | --- | --- |
| Validate structure | Is the supplied JSON admissible? | Schema version and instance pointer |
| Interpret | Which kind of thing does it denote? | Type and constraints |
| Resolve and validate | What does the value denote in the selected environment now? | Supplied spelling, resolved identity, optional normalized value and observation point |
| Authorize and use | May this actor perform this operation on it? | Current policy decision, restrictions and use-time checks |

Pass an explicit target environment, repository, worktree or snapshot, scope, frozen resource registry and effective disclosure limits. Never consult a client's unrelated checkout. Offer validation, resolution, normalization, description, suggestions and enumeration as separate capabilities. Reuse path and permission owners for all reads, including suggestions. Permission to describe a type gives no access to its instances.

## Two cases to settle

- **File.** Compare an existing repository-relative regular file below a permitted parent, a harmless misspelling, a hidden path, an escaping link and a file replaced between selection and use. Give suggestions only where even disclosing the candidate is allowed. Recheck at use or bind to a snapshot. A successful preflight cannot prevent a later race.
- **Commit.** Distinguish full object IDs from expressions. A contract requiring a full hash rejects `HEAD~2`. A contract accepting a revision expression may preserve `HEAD~2` and separately capture its resolved commit. Decide whether the use pins that object or deliberately resolves again. Object existence, object kind and reachability from a named ref are separate constraints.

A result may correctly describe a file that was deleted. Evaluate each temporal predicate at its declared phase. Replay validates historical structure against the captured schema and uses recorded observations. New inspection may test freshness separately. Never invalidate history because a worktree moved or a branch advanced.

## Exit criteria

Produce a decision table and offline counterexamples for the two cases, including a remote worktree and an inaccessible candidate. Show a bounded error with a stable code, field pointer and safe hint shared by a tool and a command. Compare repair success and disclosure risks with structural validation alone. Recommend a minimal native follow-up or stop. A validator plugin ABI, exhaustive type catalog and custom dialect remain outside this study.

## Decision from the review trial [#1598](https://github.com/plx/verona/issues/1598)

Keep the first release structural. In the [offline review](../../testing/scoped-resources.md)
both finishes with a string in `lines` were corrected in one turn each
using the existing field diagnostic. Neither repair needed environmental
information. The path was valid in both attempts. This leaves the benefit
of earlier path or commit checks unmeasured. A counterexample to checking
everything at submission is a review of a file that a later task will
create, or of a file that now exists only in a recorded result.

### What would count as the same input?

The following cases use the review's `path` and a hypothetical `revision`
parameter. Record the submitted JSON unchanged. If a host resolves it, keep
the target environment, observation point, resolved identity and any
accepted normalization separately in protected evidence. Suggestions are
optional advice. Selecting a suggestion changes the draft only. A preview,
a previous decision and possession of an object ID confer no new authority.

| Input at preview | What a structural check misses | Capture and use |
| --- | --- | --- |
| `src/retry.rs` in the selected remote worktree | A same-named file in the client checkout can have different bytes. | Resolve under the target's configured boundary. Check every link hop, current disclosure rules and file kind. Authorize the actual read there and record its source version. A fresh read observes the new version. |
| `src/rety.rs` | A nonempty string may be a typo. | A permitted directory listing might offer a correction. Without permission to disclose candidates, give the same bounded response as for an unavailable path. Never infer a correction from an unrestricted local index. |
| A protected file or hidden nearby match | Even a confirmation of existence can disclose information. | Filter before ranking, counting or paging. Disclose no hidden name, resolved target, distance, reason or omitted count. Offer text entry. |
| An allowed link whose intermediate target changes | The same spelling can now cross a protected directory and end at the same file. | Recheck the walk with `LinkWalk` at use. Refuse on a forbidden hop or if the required snapshot cannot be matched. A lexical cleanup that removes a hop is unsafe. |
| Full commit ID `53c0843899198998e167249c7d036296ff306840` | A valid spelling need not name an available commit. | Check the repository's object format, exact existence and object kind. Check reachability only when the contract requires it. Keep the full ID and the repository identity. Refuse a missing pinned object. |
| `HEAD~1` in the target repository | A valid expression can move. A full-ID-only field rejects it. | If expressions are allowed, record the expression, the observed ref state and the full resolved commit. Pin by default for this example. A request for the current value would be a new resolution and decision. |

Two checks show why the stages are separate. Using the
[offline preview example](../../../crates/verona-commands/README.md#preview-a-package-command)
with `depth` set to `quick`, the JSON preview was byte-identical when
`src/retry.rs` was absent, after creating it and after editing it. The
[reader test](../../../crates/verona-tools-fs/src/read/tests/matches.rs)
starts with an allowed link to an existing file. After one intermediate
link changes to pass through an excluded directory, the same call is
refused even though the final file is unchanged. The denial names neither
that directory nor the final file. Reproduce the link change on a Unix
host from the repository root.

```sh
bazel test //crates/verona-tools-fs:unit_tests --test_arg=--exact \
    --test_arg=read::tests::matches::a_new_intermediate_link_can_revoke_the_same_selection
```

The moving case can be reproduced using two recorded tips in this repository.
With `HEAD` at `53c0843899198998e167249c7d036296ff306840`, its first
parent was `4b724728eb12ab381f0b7bf23e2f8f0a66bf61b0`. At
`a4dc39b5e432b0e8f848e1a616b32b496f47b547` the same expression selected
`53c0843899198998e167249c7d036296ff306840`. The following checks use
explicit tips, so the reader need not move a branch.

```sh
git rev-parse --verify '53c0843899198998e167249c7d036296ff306840^1^{commit}'
git rev-parse --verify 'a4dc39b5e432b0e8f848e1a616b32b496f47b547^1^{commit}'
```

Replay uses the captured schema, observation and result. It does not walk
the live checkout, follow today's ref or require the branch still to exist.
Before a new operation, apply current permissions to the chosen object.
When a preview's pinned identity is unavailable or a fresh resolution
would change it, ask the caller to select again. Keep freshness separate
from the truth of an earlier observation.

### Repair and stopping rule

For a denied or absent path, give either caller one problem such as
`path_unavailable`, pointer `/path`, hint “Choose an accessible file in
this worktree.” For a full-ID-only field, use `commit_id_required`,
`/revision`, “Supply a full commit ID.” These examples are illustrative
and would carry the existing boundary and schema identity. Return at most
one such problem per field within the host's diagnostic budget. Do not echo
values or resolver output.

A tool caller can correct the named argument on its next authorized call.
A command caller can edit that field and preview again before starting a
scope. A visible spelling suggestion could save a failed read in the typo
case. The protected case gets no suggestion, and the changed-link case
still requires a use-time check. Earlier resolution adds a lookup even
for the successful path. There was no observed need to introduce that
cost across native inputs. Revisit only with a corpus of real path errors,
starting with an opt-in, read-only comparison of repair turns, extra lookups
and unintended disclosures in the target environment. Defer a general
extension mechanism.
