# Glossary: verona-prompt

Shared terms, including [model family](../../GLOSSARY.md#model-id-and-model-family)
and the template [digest](../../GLOSSARY.md#digests), and the Types table
are in the [root glossary](../../GLOSSARY.md); this file adds this crate's
words.

## Terms

- **Template id and template reference** use a relative registry path
  such as `system/base.md`. `TemplateId` checks it with `validate_id`
  (`crates/verona-prompt/src/template.rs`) on construction and
  deserialization. A `TemplateRef` pairs it with
  the `TemplateDigest` of the exact source text, so the journal records
  which text produced an entry and a replay can tell when it changed.
- **Template registry and override**: `TemplateRegistry`
  (`crates/verona-prompt/src/registry.rs`) maps ids to source text: the
  defaults compiled into the binary, then files in an override directory
  at the id's relative path (`TemplateRegistry::load_overrides`).
  `TemplateOrigin` says which. `render` returns a `Rendered`: the text, its
  `TemplateRef`, and the `dependencies` pulled in through `include`,
  `extends` or `import`.
- **System prompt and system block**: `assemble`
  (`crates/verona-prompt/src/system.rs`) renders a `SystemPrompt`, whose
  `SystemBlock`s come in `SystemBlockKind` order: instructions, tools,
  environment, most stable first so the prefix caches well. It is not
  `verona_provider::request::SystemBlock`, one block of a canonical
  request's system instructions with its source reference and cache
  breakpoint.
- **Section and family variant**: each block has a section, `base`,
  `tools` or `environment`. Its template is `system/<family>/<section>.md`
  when the registry holds one, else `system/<section>.md`; a variant may
  `extends` the default.
- **Environment facts**: `EnvironmentFacts`
  (`crates/verona-prompt/src/system.rs`), the working directory, platform,
  date and `GitFacts` that the caller gathers. Assembly reads no clock,
  environment, file or git. The CLI sets `git` to `Repository(GitState)`
  when it gets a [Git summary](../verona-checkpoint/GLOSSARY.md),
  `NoRepository` when discovery finds no repository, or `Unavailable`
  on error.
- **Notice**: `Notice` (`crates/verona-prompt/src/notices.rs`), a fact the
  harness tells the model, such as a changed file or date. It renders to a
  `RenderedNotice`: a user-role `Item` that starts with `AUTHORITY_LABEL`
  (`Source: Verona harness`), authored by the harness, with session
  retention. `Notice::at_tail` returns it only when no invocation is in
  flight and no tool call awaits its result. A changed file's notice carries
  the file watch's `FileChange` (`crates/verona-tools-fs/src/watch.rs`).
- **Mention and attachment**: a `Mention`
  (`crates/verona-prompt/src/attachments.rs`) is a path, a line selection
  (`path#L2-L7` or `path#L2`, a `LineRange`: lines from 1, inclusive) or an
  HTTP(S) URL, with an optional leading `@`. `AttachmentResolver` turns it
  into an `Attachment`: the mention, its `Origin` (environment id and
  resolved path, or the final URL), whether a limit cut it, and the content
  blocks. `AttachmentLimits` caps source bytes and model-facing text, 5 MiB
  and 100 KiB by default. In an `InputPart::Attachment` reference,
  `notes#L12` selects line 12 of `notes`. `Incoming::user`
  (`crates/verona-core/src/inputs.rs`) takes an `InputPart::AttachmentPath`
  literally, using `Mention::Path` unless `lines` specifies a selection.
  `Attachment.source_digest` holds the `Blake3Digest` of a complete file or
  HTTP response before decoding and selection. The receipt uses bare hex,
  or null for a clipped source or directory listing.
