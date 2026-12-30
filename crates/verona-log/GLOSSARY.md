# Glossary: verona-log

The [root glossary](../../GLOSSARY.md#logging) defines a loggable value.

## Terms

The policy types live in `crates/verona-log/src/policy.rs`.

- **Visibility** (`Visibility`) decides when approved text can appear.
  Public allows it in every build, private only under explicit development
  disclosure, and sensitive never.
- **Strategy** (`Strategy`) selects a hidden value's replacement. `Mask`
  hides the entire value, `Fixed` uses a type's constant placeholder and
  `Correlate` permits a keyed tag for equality within one execution.
- **Declared policy** (`Rules`) combines visibility and strategy. A
  `Policy<T>` supports inheriting both defaults and masking the whole value.
- **Sequence policy** (`Policy::Sequence`) determines the visibility
  of a homogeneous container. The last parameter of `Rules` defaults
  to public structure. `Sensitive` makes the entire sequence opaque and
  propagates to further sequences. See the [coverage table](README.md).
- A **request** (`Request`) describes any changes and the presence or
  absence of a reason. `Permits<T, R>` proves request `R` is legal for
  type `T` under its policy.

The representation traits live in `crates/verona-log/src/lib.rs`.

- **Approved text** is what `Loggable::write_visible` writes to `Visible`.
  `Placeholder` provides a separate static sentinel.
- A **structural derive** (`#[derive(Loggable)]`) renders the variant
  or type name and the included fields. A **transparent derive** uses
  the field's representation and inherits its policy unless the
  declaration specifies a permitted change.
- A **reviewed label** (`ProviderLabel` or `ModelLabel` in `src/labels.rs`)
  is a public spelling selected by `ModelLabels` for an exact provider and
  model pair. An unapproved name becomes `unknown`. Catalog membership alone
  grants no approval.
- A **numeric projection** (`Numeric` in `src/number.rs`) promises one
  native scalar of a specific type. A [numeric directive](../verona-log-macros/GLOSSARY.md#terms)
  applies only when that scalar is visible and matches the promise.
- **Correlation input** (`CorrelationInput`) supplies a stable domain and
  writes canonical identity components to a `CorrelationWriter`.
  Both writers return `RenderResult`. A failed write invalidates the value.
- A **correlation tag** (`src/correlation.rs`) is `tag:` followed by
  32 lowercase hex digits from keyed BLAKE3. It reveals equality across
  sessions in the same process. A fresh launch uses a new key.
- A **structured field** (`src/emit.rs`) pairs a static key with an
  approved primitive or completed text. [Message slots](../verona-log-macros/GLOSSARY.md#terms)
  produce text and never add fields of their own.
- A **logging context** (`Context` in `src/context.rs`) decides whether
  private representations are eligible. An early reader sees the strict
  fallback without reserving the process installation slot. Only a
  successful standalone CLI startup can install development disclosure.
- A **checked span** (`Span` in `src/span.rs`) carries its original
  dispatcher. A **late field** (`Late<T>`) is a setter for one
  initially empty field of that span. It keeps the interval open and
  binds the exact type and projection chosen at creation.
  A **silent span** (`Span::silent`) is empty and discards what the work
  under it logs.
- A **log projection** (`Projected` in `src/render.rs`) owns approved
  text, a native scalar or a replacement. `Visible` shares one output
  across descendants. Each value can contribute up to 1,024 bytes of
  escaped text. The root counts toward six levels and 1,024 visits,
  with up to 16 children per value and 8,192 bytes overall. A whole
  ellipsis marks truncation. A failed write discards the projection.
