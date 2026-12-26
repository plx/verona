# Interactive command arguments and safe selection

**Post-MVP research** · [Design index](README.md) · [Tracking issue #1576](https://github.com/plx/verona/issues/1576)

Stage 7 asks whether clients can present the [command contract](commands.md) without inventing a second validation language. This is a design study. [#144](https://github.com/plx/verona/issues/144) owns frontend and toolkit selection. A headless caller must always be able to supply the same values.

## Trial interaction

Use the review example with `path` and `depth`. Add a revision parameter only in the [semantic type study](semantic-types.md). Evaluate the following flow on paper or with recorded exchanges before building a client.

1. List allowed command aliases and short descriptions. After selection, bind the command revision, caller policy and parameter schema. Explain placement and requested capabilities before submission.
2. Keep a local partial draft. Derive required fields, enum choices, hints and basic controls from the structural schema. Show a suggested default distinctly from an entered value. Allow text or JSON entry when a picker is absent. An omitted option and an explicit null remain different.
3. Request a bounded page of eligible suggestions only for a supported semantic type. Evaluate file, revision and resource selection in the intended environment with the same disclosure rules as invocation. Filter before ranking and counting. Support cancellation and ignore stale replies after the user changes the draft, worktree or command.
4. Map a structured diagnostic such as `/path` to the relevant field. Show safe alternatives and their provenance. Never turn a suggested normalization into a silent edit. If a branch moves, show the previously selected and current identities only where permitted. Require reselection when a pinned identity is unavailable.
5. Preview the resolved arguments and proposed action. Cancel without starting work. On submit send typed data through the same host validation, policy, rendering and entry path as a headless caller. A client preview cannot grant permission or assert that a choice is still valid.

## Evidence for a decision

Compare one successful and one corrected submission with their headless equivalents. Include an unsupported picker, a hidden nearby file, a renamed resource, an out-of-order completion, a changed contract and cancellation before submission. Check that private candidates cannot be inferred from counts or messages. Record round trips and correction steps. Recommend the minimum client-independent operations and a fallback, or defer further work. This study commits no TUI dependency, wire change or generated form system.
