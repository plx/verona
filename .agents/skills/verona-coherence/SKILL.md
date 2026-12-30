---
name: verona-coherence
description: Find the existing owner of a Verona type or policy before adding, moving or reviewing shared behavior across Rust crates.
---

# Find the owner before editing

Start at the checkout root. Read [AGENTS.md](../../../AGENTS.md) and
[REVIEW.md](../../../REVIEW.md). Run `just owners ModelId` with the
concept's name, then try a distinctive wire key, error or operation.
The search is literal. Try `just owners TokenBudget` for the type, then
`just owners 'TokenBudget::for_request' all` for callers. An `impl` spells
the method without its type prefix. Quote punctuation in the shell and
append `all` to see every hit.
Read the listed crates' agent notes, review checklists and glossaries.

The results are leads. A macro can define a type, a fixture can look like
a declaration and another implementation can have a different name.
Search by behavior too. Follow the producer to every caller and consumer.
Mark where the value is checked, converted, sent, stored and read back.
Compare the same inputs at each entry point and pin existing bytes before
changing a writer.

- Reuse an existing owner. Keep a helper local when only one crate needs
  it. If several need the same policy, look for the lowest existing crate
  all can depend on. Only an unchanged definition and its callers can move
  mechanically outside the issue. List the move in the PR. File a follow-up
  for a move that needs a redesign.
- For shared vocabulary check [the glossary](../../../GLOSSARY.md).
  Use a validated type when some inputs are invalid, checking every
  boundary including serde. Use an opaque tag to distinguish meanings when
  every spelling is valid. Give an external representation a separate
  mirror only when its contract differs. Convert at the boundary.
- Keep distinct policies separate. In the PR name the owner and a regression
  test that exercises both paths, or explain the intentional difference.

## A token count depends on its unit (#895)

```sh
just owners BaselineTokens
git grep -nE 'at_baseline|as_marginal_|retained.*budget' -- crates/verona-{tokens,core}/src
cargo test --locked -p verona-tokens
```

From `crates/verona-types/src/tokens.rs` follow the offline estimate
through `crates/verona-tokens/src/endpoint.rs` to
`crates/verona-core/src/compaction.rs`. For a whole request use
`InputEstimate::at_baseline` before comparing against billed capacity.
Only a difference such as room for excerpts uses the marginal conversion.
Keep the provider's `u32` wire cap in
`crates/verona-provider-anthropic/src/wire.rs` and check narrowing when
lowering. A billed count can exceed that wire range.

## Five lookups for one model (#948)

```sh
just owners ModelCapabilities
git grep -nE 'prefill|forced_tool|interleav|default_effort' -- crates/verona-provider-anthropic/src
cargo test --locked -p verona-provider-anthropic --test model_capabilities
```

Trace `lower.rs`, `lower/reasoning.rs` and `cache.rs` in that adapter.
The model facts behind their decisions come from
`ModelCapabilities::for_model` in `crates/verona-catalog/src/anthropic.rs`.
Check a cloud-prefixed model and an unknown model through both the catalog
and the adapter. Keep the expected rows in `tests/model_capabilities.rs`
independent so a mistake in the catalog can fail the comparison.
