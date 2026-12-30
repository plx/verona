# Checking Claude token counts

The [drift test](../../crates/verona-tokens/tests/token_drift.rs) compares
the pinned ctok vocabulary to the [Claude count endpoint](https://platform.claude.com/docs/en/build-with-claude/token-counting).
It sends four fixed, synthetic user messages per non-deprecated Anthropic
model ID in the bundled catalog. They cover prose, Rust, multilingual
text and irregular whitespace. No workspace data, user catalog overrides,
system text or tool definitions enter the requests.

Each sample is a separate message. The offline estimate includes the
tokenizer family's message frame once. Verona's usual fragment estimator
omits that frame. The test exercises input counting only. A successful
comparison says nothing about output generation or final billed usage.

## Run locally

Ordinary CI uses a loopback fixture. To run just the drift tests offline,
use `cargo test --locked -p verona-tokens --test token_drift`.

For an authorized live check, first supply `ANTHROPIC_API_KEY` in the
environment. Then run the following from the workspace root.

```sh
VERONA_TOKEN_DRIFT_LIVE=1 cargo test --locked -p verona-tokens \
  --test token_drift -- --ignored --exact scheduled_token_drift --nocapture
```

The test sends requests only when `VERONA_TOKEN_DRIFT_LIVE` is on, as in
`VERONA_TOKEN_DRIFT_LIVE=1`. Otherwise it fails without sending any. It
uses the default Anthropic endpoint with no proxy, redirects or retries.
It makes one request at a time with a ten-second deadline. A catalog over
20 eligible IDs fails before dispatch. That caps each run at 80 requests.
Verify the current account limits and terms before enabling it.

## Schedule and interpretation

The [scheduled workflow](../../.github/workflows/token-drift.yml) runs
Tuesdays at 07:17 UTC when the repository variable
`VERONA_TOKEN_DRIFT_ENABLED` is `true`. Provide the Actions secret
`ANTHROPIC_API_KEY` separately. The job builds the test before exposing
the key to the test process. Remove the variable to disable live checks.
Push and pull request events never trigger this workflow.

Read the Actions summary for each model, tokenizer family and sample. A
sample passes when its absolute error is at most the greater of two tokens
and 5% of the endpoint count, rounded down. For example, an endpoint count
of 160 allows an error of eight tokens. The floor tolerates small differences
in short messages. The per-sample check prevents errors from cancelling
one another across the corpus.

- Any error above the tolerance fails the run and triggers a separate job
  with issue write access. It opens **Claude token count drift** with a
  link to the run unless that issue is already open.
- Missing estimators, unavailable counts, invalid responses and zero
  counts for these nonempty messages fail the run as incomplete. Only a
  measured discrepancy can open the drift issue. The report omits keys
  and raw error bodies.

On drift, reproduce the flagged sample and check the model alias,
framing and pinned tokenizer version before changing estimates. A new
family needs its own versioned cache key. Close the tracking issue after
the affected models pass again.
