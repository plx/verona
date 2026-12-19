# Review notes: verona-prompt

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-prompt`.

- Harness-authored text comes from a template under `templates/`, rendered
  through a `TemplateRegistry` in the strict environment
  (`new_environment`), so an undefined variable is an error. The result's
  `TemplateRef` (id and BLAKE3 of the exact source) is what the journal
  records, and its `blake3:<hex>` text form stays byte-identical.
- Registry keys and recorded references both use `TemplateId`. Insertion
  and deserialization reject the same invalid paths and preserve the exact
  spelling of valid ones (`ids_are_relative_slash_paths` in `src/template.rs`).
- A template edit changes what the model reads. The PR updates
  `tests/snapshots/` (`VERONA_UPDATE_SNAPSHOTS=1` rewrites the system
  prompt files; `harness_notices.txt` is edited by hand), and the reviewer
  reads that diff.
- `assemble` (`src/system.rs`) is pure: it reads no clock, environment,
  file or git, and the caller passes `EnvironmentFacts`. Blocks stay in
  `SystemBlockKind` order, most stable first, so the cached prefix
  survives.
- Each environment template distinguishes the three `GitFacts` cases
  (`src/system.rs`). Only `NoRepository` renders as "not in a git
  repository". `Unavailable` means inspection failed. A detached HEAD
  still belongs to a repository.
- A notice starts with `AUTHORITY_LABEL` and is a harness-authored user
  item. `Notice::at_tail` returns `None` while an invocation is in flight
  or a tool call awaits its result, so a notice never lands between a call
  and its result. `FileChange` (`crates/verona-tools-fs/src/watch.rs`)
  serializes into model-visible text, so its snake_case names stay
  byte-identical.
- Every frozen `Attachment` object holds its `Mention` (`freeze` in
  `crates/verona-core/src/inputs.rs`), so the mention's JSON stays readable.
  A selection keeps `path`, `start` and `end` in one object, and its
  `LineRange` checks the range when it deserializes, as the parser does.
  Only a complete file or response gets a `source_digest`. It covers the
  original bytes even when only a selection or preview reaches the model.
- An attachment reads a local path only through the caller's `Environment`,
  never `std::fs`. A URL is HTTP(S) without user info, every redirect passes
  `checked_url` (at most 10 hops), the request has a 30 s timeout, and the body
  read stops at `source_bytes + 1`. The resolver holds no credentials. Replay
  uses the stored `Attachment` and never reads the path or URL again. The
  client comes from `HttpClient::with_redirect_policy`, so it keeps the shared
  connect timeout and user agent. Today a literal path that contains `#L` and
  a digit parses as a selection (#734).
