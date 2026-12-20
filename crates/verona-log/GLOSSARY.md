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
- A **request** (`Request`) describes any changes and the presence or
  absence of a reason. `Permits<T, R>` proves request `R` is legal for
  type `T` under its policy.

The representation interfaces live in `crates/verona-log/src/lib.rs`.

- **Approved text** is what `Loggable::write_visible` writes to `Visible`.
  `Placeholder` provides a separate static sentinel.
- **Correlation input** (`CorrelationInput`) supplies a stable domain and
  writes canonical identity components to a `CorrelationWriter`.
  Both writers return `RenderResult`. A failed write invalidates the value.
