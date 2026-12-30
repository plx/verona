# Verona documentation

| Page | What it covers | Owner |
| --- | --- | --- |
| [User guide](user-guide.md) | Build the CLI, inspect a session and read its frozen requests | [Headless CLI](https://github.com/plx/verona/issues/40) and [Inspector](https://github.com/plx/verona/issues/43) |
| [Terminal inspector](tui.md) | Open a project, filter lists and follow keyboard and pointer controls | [Terminal client](https://github.com/plx/verona/issues/144) |
| [Add a diagnostic](logging.md) | Write a checked event, test privacy and review what reaches each observer | [Logging and tracing](https://github.com/plx/verona/issues/1053) |
| [Building with Bazel](build.md) | Build, test and lint the workspace, find a crate's targets and see what Cargo still does | [Workspace foundation](https://github.com/plx/verona/issues/4) |
| [Testing a change](testing.md) | Choose a kind of test, run more cases, replay a failure and see what the tests leave out | [Verification practices](https://github.com/plx/verona/issues/524) |
| [Configuration](configuration.md) | Layer precedence, storage overrides and built-in sections | [Layered configuration](https://github.com/plx/verona/issues/38) |
| [Protocol](protocol.md) | Command envelopes, event delivery and replay cursors | [Engine API and wire protocol](https://github.com/plx/verona/issues/39) |
| [Model roles](roles.md) | Model selection, provider priority and fallback | [Roles and resolution](https://github.com/plx/verona/issues/14) |
| [Open Responses](testing/open-responses.md) | HTTP streaming, optional WebSocket turns and compaction, endpoint capabilities and acceptance tests | [Compatibility adapters](https://github.com/plx/verona/issues/11) |
| [OpenAI on Azure](testing/azure.md) | Deployment names, Entra ID, resource keys and offline replay | [Cloud transports](https://github.com/plx/verona/issues/12) |
| [Claude on Bedrock](testing/bedrock.md) | Opt-in AWS transport, inference profiles and local replay | [Cloud transports](https://github.com/plx/verona/issues/12) |
| [Language-server client](../crates/verona-lsp/README.md) | Headless stdio sessions, document synchronization and diagnostics | [Language servers](https://github.com/plx/verona/issues/32) |
| [Vertex AI](testing/vertex.md) | Configure Google credentials and replay Claude and Gemini exchanges offline | [Cloud transports](https://github.com/plx/verona/issues/12) |
| [Serena over MCP](testing/serena.md) | Try symbol navigation on a small C++ project and compare it with built-in tools | [Language servers](https://github.com/plx/verona/issues/250) |
| [Tool sources](../crates/verona-tools/README.md) | Tool registration, namespaces, trust and catalogue changes | [Tool framework](https://github.com/plx/verona/issues/21) |
| [Local Agent Skills](../crates/verona-skills/README.md) | Skill discovery roots, manifest fields and validation | [Skills](https://github.com/plx/verona/issues/28) |
| [Lifecycle hooks](../crates/verona-hooks/README.md) | Host handlers, tool input edits, refusals and recorded outcomes | [Hooks](https://github.com/plx/verona/issues/29) |
| [Script runtime](../crates/verona-script/README.md) | Monty worker setup, concurrent host calls and suspension snapshots | [Script runtime](https://github.com/plx/verona/issues/31) |
| [Source outlines](../crates/verona-syntax/README.md) | Rust and Python symbols, byte ranges, grammar selection and linked size | [Syntax layer](https://github.com/plx/verona/issues/33) |
| [File checkpoints](../crates/verona-checkpoint/README.md) | Snapshot, compare and explicitly restore selected files | [Checkpoints and Git](https://github.com/plx/verona/issues/37) |
| [Platforms](platforms.md) | Supported hosts, CI coverage and native Windows gaps | [Workspace foundation](https://github.com/plx/verona/issues/4) |
| [Claude token drift](testing/token-drift.md) | Compare offline estimates with reference counts and interpret scheduled reports | [Token estimation](https://github.com/plx/verona/issues/17) |
| [Binary packages](releases.md) | Download, install, verify and stage a release | [Release tooling](https://github.com/plx/verona/issues/46) |
| [Dependency audit](dependency-audit.md) | License allowlist, RustSec advisories, and checks for release dependencies | [Release tooling](https://github.com/plx/verona/issues/46) |
| [Decision evaluation](testing/decision-evaluation.md) | Approval rubric, frozen evidence and grouped evaluation cases | [Decision evaluation](https://github.com/plx/verona/issues/546) |
| [Scoped review experiment](testing/scoped-resources.md) | Compare eager and deferred tools, manual fragments and retained views offline | [Headless review](https://github.com/plx/verona/issues/1597) |
| [Prompt regressions](testing/prompt-regressions.md) | Score headless tasks and compare decision contexts offline | [Test kit](https://github.com/plx/verona/issues/44) |
| [Provider smoke tests](testing/provider-smoke.md) | Approve a limited live check and review offline replay candidates | [Test kit](https://github.com/plx/verona/issues/44) |
| [Harbor adapter](../bench/harbor/README.md) | Run Verona in Linux tasks and collect each trial's journal | [Benchmark adapter](https://github.com/plx/verona/issues/45) |
| [Data model specification](spec/data-model.md) | Journal facts, context, scopes, invocations and immutable objects | [Session data model](https://github.com/plx/verona/issues/5) |
| [Workspace references](workspace-references.md) | Attach file evidence to a checkpoint and report drift during rewind | [Session data model](https://github.com/plx/verona/issues/5) |
| [Glossary](../GLOSSARY.md) | One name and one type for each concept, and the issues that will change them | [House in order](https://github.com/plx/verona/issues/715) |
| [Review checklist](../REVIEW.md) | What every reviewer checks on every pull request, and each crate's own risks | [House in order](https://github.com/plx/verona/issues/715) |

## Design proposals

These pages describe planned work. Start with the scoped resources overview for the delivery order and the boundary of the first experiment.

| Page | What it covers | Owner |
| --- | --- | --- |
| [Scoped resources](spec/resources/README.md) | Proposed architecture and headless experiment | [#1568](https://github.com/plx/verona/issues/1568) |
| [Resource labels and packages](spec/resources/packages.md) | Roots, exports, aliases and immutable revisions | [#1569](https://github.com/plx/verona/issues/1569) |
| [Native JSON Schema profile](spec/resources/schemas.md) | Validation, references and provider projections | [#1570](https://github.com/plx/verona/issues/1570) |
| [Rendering profiles](spec/resources/templates.md) | MiniJinja for command text and tool views | [#1571](https://github.com/plx/verona/issues/1571) |
| [Static manuals](spec/resources/manuals.md) | Agent Skills import and section visibility | [#1572](https://github.com/plx/verona/issues/1572) |
| [Tool modes](spec/resources/tools.md) | Callable contracts and progressive disclosure | [#1573](https://github.com/plx/verona/issues/1573) |
| [Supervised execution](spec/resources/execution.md) | Packaged tool launch and failure semantics | [#1573](https://github.com/plx/verona/issues/1573) |
| [Result views](spec/resources/views.md) | Retained evidence and model-facing text | [#1573](https://github.com/plx/verona/issues/1573) |
| [Typed commands](spec/resources/commands.md) | Arguments, admission and scope outcomes | [#1574](https://github.com/plx/verona/issues/1574) |
| [Contextual types](spec/resources/semantic-types.md) | Deferred validation and resolution study | [#1575](https://github.com/plx/verona/issues/1575) |
| [Interactive command input](spec/resources/interactive-input.md) | Deferred argument editing and completion study | [#1576](https://github.com/plx/verona/issues/1576) |
