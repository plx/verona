# Glossary: verona-skills

Shared terms, including the meanings of
[snapshot, grant and ceiling](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Skill**: a directory holding a `SKILL.md`,
  [front matter](../../GLOSSARY.md#front-matter) (`Metadata`) and a Markdown
  body, parsed by `Skill::parse` (`crates/verona-skills/src/skill.rs`).
- **Skill name**: `SkillName` (`crates/verona-skills/src/skill.rs`), text
  normalized to NFKC and then checked: 1 to 64 characters, lowercase
  letters, digits and single inner hyphens. `Metadata.name` also equals its
  directory's name. Lookups such as `Snapshot::package` take a `SkillName`,
  so the model's text is normalized first.
- **Root and boundary**: a `Root` (`crates/verona-skills/src/discover.rs`)
  is a directory whose children may be skills, plus the boundary that every
  resolved file must stay inside, a
  [path boundary](../verona-config/GLOSSARY.md#terms). The first valid
  manifest for each name wins in the
  [root order](README.md#discovery-order) the CLI supplies.
- **Package root**: the physical directory of one skill. `load_skill`
  returns it for running bundled scripts, and `skill://NAME/path` names a
  bundled file (`resource_uri`, `parse_resource_uri` and `resolve_resource`,
  `crates/verona-skills/src/load.rs`).
- **Skill catalog**: `Snapshot` (`crates/verona-skills/src/snapshot.rs`),
  the skills frozen for one epoch, each an `Available` with its
  `manual_ref`. Its `Inclusion` is `listed`, `shadowed` by an earlier skill
  of the same name, or `over_limit` when its listing line does not fit in
  `DEFAULT_LISTING_BYTES` (8192 bytes). Error text calls it the frozen
  catalog.
- **Manual**: `Manual` (`crates/verona-model/src/capability.rs`), a skill's
  name, description and exact source, stored as an object.
- **Static manual**: `StaticManual` in
  `crates/verona-skills/src/snapshot/manual.rs` holds a native label,
  package revision and ordered `ManualFragment` values. The root has no
  section key. Each fragment supplies one literal `Manual`.
- **Manual references**: `ManualReferences` in
  `crates/verona-skills/src/scope.rs` maps section keys to immutable
  objects. Aliases share one set of references.
- **Activation**: A skill request to `load_skill` (`LoadSkill`) returns an `Activation`
  receipt, and the engine adds the skill's manual to context with region
  retention. `ScopedSkill` (`crates/verona-skills/src/scope.rs`) activates
  one through the enter tool's `skill` argument, so the manual leaves
  context when that scope finishes.
- **Allowed tools, ceiling and permit**: `allowed-tools` in the front
  matter only requests tools. The host's ceiling for a skill is a
  `[[permissions.skill_grants]]` entry, an absolute manifest path and an
  `allow` list, read from host settings only (`Policy`,
  `crates/verona-skills/src/grants.rs`). A `Permit` is the intersection of
  the two at activation, journaled as a grant. This ceiling is not the
  permission `Ceiling`.
