# Review notes: verona-skills

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-skills`.

- A skill only requests tools; the host grants them (`src/grants.rs`).
  Ceilings come only from host settings, never from a checkout, and a
  skill inside an untrusted workspace gets none. A `Permit` is the
  intersection by whole-`Rule` equality, never by tool name, and one
  unsupported `allowed-tools` entry voids the request. `Policy::include`
  rechecks each stored permit against the current ceiling, catalog winner,
  manual and activation entry before applying it.
  ([spec 12.1](../../docs/spec/data-model.md#121-current-controls-and-grants))
- Every file that discovery or `resolve_resource` returns is canonical, a
  regular file, and inside its root's boundary (for a resource, inside the
  package too). The check is `PathBoundary`
  (`crates/verona-config/src/boundary.rs`), shared with `verona-commands`.
- `Permit` (tagged `verona_skill_activation`), `Activation` and the
  catalog `Snapshot` are stored, and their JSON stays byte-identical. The
  tag matters: `verona-core` picks a grant's type by trying each shape in
  turn (`crates/verona-core/src/scheduler.rs`).
- A name from the model is parsed into a `SkillName`, which normalizes it
  to NFKC as the manifest's name was, before it is compared with a stored
  name. Lookups take `&SkillName`, and `skill://` paths are written and
  read only by `resource_uri` and `parse_resource_uri` (`src/load.rs`).
- Parsing follows the Agent Skills specification revision pinned in
  `README.md`. A parser change passes
  `//crates/verona-skills:reference_test`, which compares the corpus with the
  upstream validator. A new revision updates the revision and the archive
  digest in `MODULE.bazel` together.
- The first valid skill of each name wins. Check precedence, disabled
  sources and relocated homes through the CLI's production discovery
  and snapshot tests in `crates/verona-cli/src/skills/tests.rs`.
- The listing is model-visible and frozen per epoch. `DEFAULT_LISTING_BYTES`
  counts bytes, heading and newlines included, and a shadowed or over-limit
  skill stays recorded with its `Inclusion`.
