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
