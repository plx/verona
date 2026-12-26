# Resource labels, packages and revisions

**Design proposal** · [Design index](README.md) · [Tracking issue #1569](https://github.com/plx/verona/issues/1569)

A caller can ask for `read.matches` without knowing where Verona lives. A recorded call must remain intelligible after someone moves the installation, rebinds `read` or edits its executable. Use three names at three different boundaries.

| Boundary | Example | Meaning |
| --- | --- | --- |
| User or model | `read`, `read.matches`, `/review` | An alias in a particular binding environment, with a mode or command syntax |
| Resource graph | `@builtin//read:tool` | A logical root, a package in it and a named resource |
| Captured invocation | `@builtin//read:tool`, revision R, mode `matches` | The exact definition, dependencies and implementation selected for that request |

## Labels and roots

The proposed v1 grammar is deliberately small. The resolver accepts a fully qualified label anywhere. A shorter spelling requires an explicit referring package.

```text
label   = "@" name "//" package ":" name | "//" package ":" name | ":" name
package = name ( "/" name )*
name    = [a-z][a-z0-9_-]*
```

`:manual` stays in the current package. `//review:command` stays in its logical root. Neither depends on the process working directory. Expand both before comparing or persisting. Names are case-sensitive. Reject empty components, traversal, backslashes, escaped separators, implicit targets and filesystem paths. Preserve imported display names separately. If an external name cannot be represented, require an explicit mapping or report it, never a lossy transliteration. A section key, a mode and a JSON Pointer each have separate fields. None changes the label grammar.

The host binds `builtin` to embedded resources or a prepared installation, `user` to approved user content and `workspace` to an enabled project source. Additional names such as `acme` require host registration. A root records its origin, boundary, trust and discovery inputs. A package cannot register a root, assert its own trust or grant access. Use `ConfigRoot` from `verona_instructions::config_root` for project selection. Preserve enabled legacy roots, search order and diagnostics at their import boundaries.

## Packages and exports

A package is a resource container. It can export several tools using the same executable, or just a manual. The following draft `package.yaml` illustrates named resources in `@builtin//read`. The kind comes from the declaration. Both `manual` and `advanced` name manuals.

```yaml
version: 1
resources:
  tool:     {kind: tool, source: tool.yaml, public: true}
  manual:   {kind: manual, source: MANUAL.md, public: true}
  advanced: {kind: manual, source: manuals/advanced.md, public: true}
  windows:  {kind: view, source: views/windows.jinja, public: false}
  records:  {kind: schema, source: schemas/windows.json, public: false}
```

1. Visit only the package locations the host registered or immediate candidates within a designated source. A manifest defines the inventory. Without one, recognize `MANUAL.md`, `COMMAND.md` and `tool.yaml` at the candidate root as public `:manual`, `:command` and `:tool`. An explicit manifest replaces inference. No code, template, shell or package installer runs during discovery.
2. A nested directory is private supporting material unless independently designated and marked as a package. A parent cannot address a nested package through a file shortcut. Fixtures, examples and vendored trees do not become candidates by recursion. Reject duplicate keys, conflicting declarations, missing files, unknown kinds or versions, and unsupported required features.
3. Distinguish a package-relative file, a private named resource, a public export and a model-visible listing. A private name resolves only from its own package. Public permits cross-package references subject to policy. Neither visibility level puts content into a prompt. Files that need no external identity stay files.
4. Bound file count, bytes and resolution depth. Resolve declared sources inside the package and the host boundary using [PathBoundary](../../../crates/verona-config/src/boundary.rs). Enforce applicable access policy at **every** link hop through `LinkWalk`. Open the checked target. Reject escapes, special files, cycles and unsafe changes during capture. [#1392](https://github.com/plx/verona/issues/1392) owns the ignore and protected-path decision for project skills and commands. Apply its documented rule at their adapters. Keep a newly unsupported project source unavailable rather than silently widening discovery.

The resolver takes a referring package, a label, an expected kind and a frozen registry. Expand the label, check root and export visibility, check kind, then bind declared dependencies. Resolve a local view as `:windows` or an exported one as `@standard//views/source:windows`. Use explicit references, no global path search. Report a bounded, disclosure-safe reference chain for a missing dependency, kind mismatch or cycle. A failed refresh leaves the previous valid snapshot intact.

## Aliases and activation

Build typed alias tables from host bindings. `read` binds a tool, `/review` selects a command and manual lookups require a manual. Resolve the tool alias before selecting its mode. Preserve source qualification and MCP names in the tool registry. Never turn a provider spelling into a package label by splitting punctuation.

A duplicate native binding in the same namespace is an error. Protect built-ins from workspace shadowing. A host may deliberately select another non-protected winner and must record that choice. Imported skill and command precedence stays explicit, with shadowed candidates retained for inspection. A scope inherits bindings and may add fresh names. Reject local rebinding in v1. A fold removes its additions, a sibling cannot see them, and a rewind derives them from the selected path. Lookup checks availability and authorization independently of the spelling.

## Freeze the binding

At registration, collect the manifest or inferred inventory, relative names, kinds, metadata, source bytes, declared assets, templates, schemas, manuals, executable and selected platform/runtime identity. Include the resolved revisions of all external dependencies. Hash a versioned, length-delimited inventory ordered by logical name with Verona's existing BLAKE3 digest types. Exclude absolute installation paths, timestamps and traversal order. Keep provenance and trust alongside the digest. A relocated, identical package keeps its revision. A changed private schema, script or linked package changes it. A built-in may use a build identity plus the digests of any separately loaded content.

Capture a single package revision first. Store immutable inputs or references in the project object store. Freeze the effective aliases, source decisions and mode mappings with the epoch/request. A digest alone cannot recover missing bytes. Launch only a prepared immutable copy of the bound implementation. If that copy is unavailable or current authorization has been withdrawn, refuse the call. Never substitute the latest revision. A newly authored local tool goes through the same explicit capture and activation path at a permitted update boundary. Registration installs no hook and grants no privilege.

Replay consumes recorded facts. New inspection may report an unavailable object. Neither operation rediscovers packages. Keep the reducer free of I/O. Use existing object references and typed digests, and preserve historical encodings when extending records.

## Evidence for acceptance

Resolve the same fixture from two working directories and in reversed enumeration order. Change an exported dependency between request and response. Exercise ambiguous aliases, a wrong-kind private target, a nested fixture, a symlink outside a root, an invalid refresh and sibling scopes. Verify the old request uses its old binding or fails before launch. Packaging and distribution remain separate work in [#134](https://github.com/plx/verona/issues/134).
