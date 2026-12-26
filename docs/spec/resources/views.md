# Structured results and model-facing views

**Design proposal** · [Design index](README.md) · [Tracking issue #1573](https://github.com/plx/verona/issues/1573)

A successful packaged mode returns a checked JSON value. A view answers a separate question about how much of that evidence to show and how to lay it out. The host keeps execution status, completeness, omissions, provenance and permitted artifact references outside the author's control.

## Capture before display

Extend [ToolResult](../../../crates/verona-tools/src/result.rs) along its existing separation of `structured`, model-facing `content` and client-only `rendering`. Require a conforming value on the new native success path. Keep existing unstructured and MCP results readable. Never derive structured data from rendered text. Never send two full copies merely because a provider transport uses JSON.

1. Validate success against the [mode's bound schema](schemas.md). A broken success payload is an output-contract error. Keep the execution history, including uncertain effects. Validate a domain error against its own envelope.
2. Record the call, bound revisions, authoritative value or immutable object reference, source version when known and actual completeness. Use the existing [spill path](../../../crates/verona-context/src/spill.rs) for large evidence. Keep host retention limits distinct from what the operation scanned. An incomplete object must never masquerade as the complete checked value.
3. Choose the mode's default view, or another permitted view bound to the same result contract. A validated string displays directly. A one-field template such as `{{ result.report }}` supplies the text-field shortcut. Without a template use a bounded host JSON preview or a reference. Keep newlines in the decoded text.
4. Render once under the [view profile](templates.md). Preserve the selected view identity, revision, limits and exact delivered content or reference together with the frozen request. A failure uses the host preview or a short diagnostic and reference. Never retry execution because a view failed.

## Example of a view context

```json
{
  "result": {
    "path": "src/retry.rs",
    "source_version": "snapshot:17",
    "scan_complete": true,
    "windows": [
      {"start_line": 3, "end_line": 4, "match_lines": [3],
       "text": "if n < limit && retry {\n    again();"}
    ]
  },
  "invocation": {"tool": "read", "mode": "matches"},
  "presentation": {"shown_windows": 1, "omitted_windows": 0}
}
```

`result` is the captured value. The host supplies the other two closed records. Bind the result part of the context by schema identity at registration and validate the complete context at rendering. Do not expose unrelated arguments, scope state or live files. A template can opt into mock XML as plain text.

```jinja
<read-result path="{{ result.path | attr_escape }}">
{% for w in result.windows[:presentation.shown_windows] %}
<window lines="{{ w.start_line }}-{{ w.end_line }}" hits="{{ w.match_lines | join(',') }}">
{{ w.text }}
</window>
{% endfor %}
</read-result>
```

The source line keeps `<` and `&&`. There is **no XML validity guarantee**, XML transport, CDATA requirement or XML parser. Use a safe fence for text that might mimic closing tags. Treat both the template's output and embedded markup as tool data. Never read status, permissions, lifecycle proposals or retry instructions from that text. A derived machine decision requires an explicit operation with its own contract.

## Budget, retention and replay

Reserve space for host-owned facts first. Distinguish a stopped scan, a capture limit and a view omitting complete records. For example, “Scanned the whole file. Showing 2 of 12 windows” differs from “Scan stopped at line 400. Showing both windows found so far.” Use an unknown count when necessary. Plan a bounded prefix of complete windows before rendering. If even one cannot fit, show a reference and the reason. The host can only certify its own selection. A custom template may omit detail. It cannot certify completeness.

A folded outcome may retain a reference to exact evidence. To inspect it later, authorize the requester, verify the object and compatible view, and produce a new presentation labeled as historical. Never reopen a changed source, mutate old requests or fill missing evidence by rerunning a tool. Report missing, expired or inaccessible data safely. Follow existing object retention policy and [#266](https://github.com/plx/verona/issues/266).

Test the same JSON as direct text where applicable, plain window headings and mock XML. Include embedded quotes, `</window>`, a fake finish proposal, large records, partial scans, a broken renderer after a mutation and a revised template. Compare exact old request bytes on replay and a launch counter of one after a second inspection.
