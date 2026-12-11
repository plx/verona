# Local Agent Skills

A skill is a directory containing a `SKILL.md` manifest. Its YAML frontmatter requires a name that matches the directory and a nonempty description. Verona supports the optional license, compatibility, metadata and allowed-tools fields. The parser preserves the Markdown following the YAML delimiter. Paths and tool names in a manifest are data until a host chooses to use them. [Agent Skills specification](https://agentskills.io/specification)

Use `discover::standard_roots` for Verona, Codex and Claude layouts. It examines `.verona/skills`, `.agents/skills`, `.claude/skills` and `.codex/skills` from the working directory up to the project root, followed by the Verona user configuration's `skills` directory and the compatible directories under the user's home. To supply a host-selected set of locations or a different order, pass explicit `Root` values to `discover`.

Each immediate package directory is checked for `SKILL.md`, with `skill.md` accepted as a fallback. Discovery returns every distinct valid manifest in search order, including separate packages that share a name. Each problem identifies the path and the failing constraint. Symlinked packages must resolve inside the boundary of their search root. The normal project boundary is the repository, so packages can share instructions from a common project directory.

## Validator conformance

Run `just skill-conformance` with Python 3.11 or newer to compare Verona and the upstream `skills-ref validate` CLI on each fixture. The job installs the pinned validator in a temporary virtual environment and removes it after testing. A validator execution error also fails the check. `just ci` checks the same corpus against the expected results offline.

The tested Agent Skills specification and validator share revision `83021e2be457a9b6679148719c1f6074f0ad975e` (November 4, 2026). The reference requirements pin the source archive digest and dependency versions. Update the revision and digest together and rerun the differential corpus when adopting a new specification. [Tested specification and reference code](https://github.com/agentskills/agentskills/tree/83021e2be457a9b6679148719c1f6074f0ad975e)
