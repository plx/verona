# Provider contract smoke tests

The [weekly workflow](../../.github/workflows/provider-smoke.yml) checks
whether the current adapters can still use five fixed API contracts.
It starts disabled. Pushes and pull requests only run the offline tests.

| Provider | Requested model | Transport | Approval variable suffix |
| --- | --- | --- | --- |
| [Anthropic](https://platform.claude.com/docs/en/build-with-claude/streaming) | `claude-haiku-5-5` | Messages SSE | `ANTHROPIC` |
| [OpenAI](https://developers.openai.com/api/docs/models/gpt-5.4-nano) | `gpt-5.4-nano-2026-03-17` | Responses SSE | `OPENAI` |
| [Gemini](https://ai.google.dev/api/generate-content) | `gemini-3.5-flash-lite` | GenerateContent SSE | `GEMINI` |
| [SubQ](https://docs.subq.ai/endpoints/decisions-api/) | `subq-snap-1.3` | Native Decisions | `SUBQ` |
| [OpenRouter](https://openrouter.ai/docs/guides/features/decisions-schema) | `typesafe/jev-1.14` | Jev Decisions | `JEV` |

## Approve a scheduled run

1. Verify current model availability, pricing, account quotas and spending
   limits with the provider. A previous trial or promotion gives no assurance
   about the next call. Use a dedicated, spend-limited key. The smoke tests
   do not read the CLI's stored credentials.
2. For each approved provider set the Actions secret
   `VERONA_SMOKE_<suffix>_KEY` and the repository variable
   `VERONA_SMOKE_<suffix>_UNTIL`. For example, Snap uses
   `VERONA_SMOKE_SUBQ_KEY` and `VERONA_SMOKE_SUBQ_UNTIL`.
   The value is an absolute Unix timestamp in seconds. Choose a time after
   the Wednesday 06:43 UTC schedule, allowing time for queueing and build.
   The window must end between one minute and six days after the plan runs.
   Leave other windows unset.
3. Set the repository variable `VERONA_PROVIDER_SMOKE_ENABLED` to `true`.
   The plan fails on empty selection or an invalid window. Only the compiled
   probe for each selected provider receives its key. A missing key fails
   that job. Manual reruns cannot repeat the spend.
4. After the run, clear the windows and disable the switch. To approve a
   later run, check the terms again and issue fresh windows.

Each provider gets two synthetic requests at most, and neither depends on
the reply to the other. OpenAI's second request also holds the first prompt
and a fixed answer to it, as the second turn of a session does. So it checks
that the API accepts an earlier answer. There are no redirects or retries.
Each request has a 20-second deadline, a 1,024-byte JSON budget and a
128 KiB response ceiling. The expiry is checked before
each dispatch. Text requests cap generation at 128 tokens. Decisions
requests contain one binary and one two-option question, in opposite
orders on the two cards. These endpoints have no generation-limit field.
The test rejects usage above 512 input or 128 output tokens per call and
requires Snap's zero output count. Reported counts are checked after the
call. They cannot enforce a provider-side billing limit.

## Read the result and review a refresh

The checked-in [fixtures](../../crates/verona-testkit/tests/provider_smoke/fixtures)
start with synthetic data. The test strictly replays their HTTP requests
through the actual adapters before sending anything. It uses fixed public
origins. Only reviewed request paths and bodies are reused. For each live
response it replays the actual bytes on loopback with dummy credentials,
then replays the sanitized candidate. Generic cassette recording stays
disabled in CI. The decision crate's `replay` feature adds clients limited
to IPv4 loopback with a fixed dummy key and no environment proxy.

A passing stream must finish normally with text, the requested model, a
response ID and usable token counts. The decision backends check every
question ID and type, option label, probability and confidence. Jev also
accepts its documented dated return ID. Quota errors, unavailable models,
timeouts, missing fields and malformed responses fail the run. Inspect the
provider, HTTP status or failure category in the job. Error bodies are
discarded. Check actual model availability or API changes before updating
the contract.

Each successful provider job retains a `provider-smoke-<provider>` artifact
for seven days. Its `provider-smoke.json` records the workflow run ID,
capture time, contract version, requested model and a versioned HTTP
cassette. The retained response includes the returned model, event
structure, usage and validated choice scores. IDs and free text in streams
are replaced. No response metadata outside the projection is required.

1. Download one artifact, inspect its provenance and compare it with the
   corresponding file in the fixtures directory. Check that the inputs
   remain the two public examples. Inspect the diff for private data.
2. In a review branch replace the matching fixture, for example
   `subq.json`, with that file. Run the offline suite from the workspace
   root.

   ```sh
   cargo test --locked -p verona-testkit --test provider_smoke
   ```

3. Submit the diff for review with the workflow run link. The workflow
   cannot commit changes. Keep the original Snap adapter cassette and
   [frozen evaluation](decision-evaluation/final.md) separate. A different
   answer is an observation. This suite never updates correctness labels
   or changes approval policy.
