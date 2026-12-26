# The native JSON Schema profile

**Design proposal** · [Design index](README.md) · [Tracking issue #1570](https://github.com/plx/verona/issues/1570)

Every native tool mode binds an input schema and a successful-output schema. A typed command binds parameters and optionally an outcome contract. A rendering profile validates its whole context. All four boundaries use the same structural rules. A schema describes data. It never grants access or selects an executable.

## Contract for version 1

Use JSON Schema Draft 2020-12 [Core](https://json-schema.org/draft/2020-12/json-schema-core) and [Validation](https://json-schema.org/draft/2020-12/json-schema-validation) with this proposed allowlist. This profile applies only to new native declarations. Do not reinterpret recorded schemas, MCP documents, provider-native operations or legacy command contracts as profile v1.

| Area | Accepted in the first profile |
| --- | --- |
| Document | An object schema. Root `$schema` may be absent or exactly `https://json-schema.org/draft/2020-12/schema`. An absent value selects that dialect. |
| Common | `type`, `enum`, `const`, `$defs` and local `$ref`. Allow a single type or a type plus `null`. |
| Objects | `properties`, `required` and boolean `additionalProperties`. Require `additionalProperties: false` on native record definitions. |
| Arrays | One `items` schema, `minItems` and `maxItems` |
| Numbers and strings | `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `minLength` and `maxLength` |
| Annotations | `title`, `description`, `examples`, `default` and `format`. Reserve `x-verona` as a metadata object. |

After resolving references require an object value for callable arguments, command parameters and rendering contexts. A success value or scope outcome may have any supported declared type, including a plain string. Require a type on concrete definitions. A reference may carry annotations only. Require declared properties for all required names. Distinguish an omitted field from explicit `null`. Apply no implicit coercion, default insertion, key stripping or truthiness conversion. An author who wants a fallback must define how the consumer handles omission. Check annotated defaults and examples against their own contracts at registration.

Reject malformed schemas, duplicate keys, other keywords, unbounded reference cycles and unsupported dialects at registration. This intentionally excludes dynamic references, recursion, arbitrary regular expressions, composition and custom vocabularies in the first native profile. Validate keyword names only at schema positions. For example, a property literally called `format` is an ordinary property. Accept `x-verona` metadata for inspection, strip it on export where necessary and explicitly report that semantic checks are unavailable. Reject any declaration requiring semantic enforcement. Do no filesystem or Git queries as a side effect of validation. See [semantic types](semantic-types.md).

## Binding and compilation

1. The manifest binds a schema name to an inline document, a declared package file or a typed [resource label](packages.md). Use the same resolver for all consumers. An exported schema can be reused across packages. Within a schema, allow only `#/$defs/...` JSON Pointer references to its own definitions in v1. A label is never a URI fetch. Reject missing targets, wrong kinds, recursive expansion, remote, absolute file and relative file references. No network or ambient loaders.
2. Check the profile and compile once per canonical schema, profile version and frozen dependency identity. Bound source bytes, nesting, reference expansion, instance size and returned diagnostics. Check expanded size before inlining, even for an acyclic graph. An invalid mandatory schema makes the resource unavailable. Never invoke it unchecked.
3. Build on [CompiledSchema and SchemaCache](../../../crates/verona-tools/src/validate.rs). Keep the canonical schema with the binding. Feed explicit contexts to the renderer via its caller. Keep the shared compiler out of the pure session model and avoid a second implementation in commands or prompts.
4. On failure give a stable code, boundary, schema identity and revision, instance pointer, schema pointer where known, expectation and a short repair hint. For example, `/before` must be a nonnegative integer. Do not copy raw input, protected candidates or host paths into diagnostics. Cap the count and signal omitted problems.

## Provider projections and invocation

The model gets the active input and its reachable definitions. Output schemas stay available for inspection. Start from the canonical input, project for the selected provider using the [existing schema utilities](../../../crates/verona-tools/src/schema.rs), and record what was sent and any losses. The current `SchemaSubset` serves script stubs. Applying a projection to model calls is new work. Inline supported references or drop annotations where needed. Never silently turn an optional property into a required one or remove a required input. If a usable definition cannot be expressed, use the existing dispatch fallback when safe, otherwise omit the mode with a reason.

Resolve the response against that request. Validate the provider envelope, then the selected canonical arguments before hooks. Revalidate rewritten values strictly and authorize the final call. A projection that drops `minimum` cannot admit `before: -1` on the host. Existing [scheduler repair](../../../crates/verona-core/src/scheduler/arguments.rs) stays explicit on its current paths. Never repair native parameters, post-hook values, successful outputs, render contexts or recorded outcomes. A bad result is a contract failure after execution, with effects potentially already committed.

## Conformance cases

Use one shared corpus through at least two consumers. Test absent versus null, string versus number, undeclared keys, local references, a property named like a keyword, invalid defaults, non-local requests, cycles, size limits and an unknown extension. Compare a provider projection to its host contract and replay its frozen bytes after a schema edit. Keep earlier-draft MCP fixtures and existing repair tests green.
