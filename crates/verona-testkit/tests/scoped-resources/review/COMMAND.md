---
description: Check retry handling in a source file.
parameters: ":parameters"
caller: user
placement: scope
goal: "Review retries in {{ params.path }}"
manuals: []
result_contract: ":findings"
---
Review {{ params.path }} for retry behavior. Cite the matching lines and
the call that provided the evidence. Consult the reader's windows section
if needed.
