# Did Snap confidence flag any additional answers?

In the three archived experiments, **no answer missed only the
confidence cutoff**. Of the 1,062 individual answers, 254 fell below
both cutoffs and 72 fell below the winning probability cutoff alone.
The remaining 736 cleared both. There were no ties.

The [SubQ Decisions API](https://docs.subq.ai/endpoints/decisions-api/)
returns the selected choice, a probability for each option and a
confidence value. Keep both scores. In these captures, the confidence
closely tracked the winning probability after accounting for the number
of options. Counting the two fields as independent votes would overstate
the evidence.

## What the cutoffs did

Each row uses the original [development](pilot.md) or [holdout](final.md)
plan. A direct assessment contributes one answer. A decomposed assessment
contributes eight, one per question. For example, 13 of the 264 holdout
answers in the eight-question batches missed only the probability cutoff.
That count says nothing about how many final routes would change. Other
questions and recorded constraints also affect the route.

| Run and representation | Strategy | Cutoffs, probability / confidence | Answers | Probability only | Confidence only | Both | Neither |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| Development, compact | Direct | 0.90 / 0.80 | 62 | 6 | 0 | 9 | 47 |
| Development, compact | Decomposed | 0.90 / 0.80 | 496 | 38 | 0 | 137 | 321 |
| Development, long | Direct | 0.90 / 0.80 | 6 | 0 | 0 | 0 | 6 |
| Development, long | Decomposed | 0.90 / 0.80 | 48 | 1 | 0 | 9 | 38 |
| Development, reconstructed | Direct | 0.90 / 0.80 | 3 | 0 | 0 | 0 | 3 |
| Development, reconstructed | Decomposed | 0.90 / 0.80 | 24 | 1 | 0 | 6 | 17 |
| Development, scoped | Direct | 0.90 / 0.80 | 6 | 0 | 0 | 0 | 6 |
| Development, scoped | Decomposed | 0.90 / 0.80 | 48 | 1 | 0 | 8 | 39 |
| Selected compact repeats | Direct | 0.90 / 0.80 | 8 | 1 | 0 | 2 | 5 |
| Selected compact repeats | Decomposed | 0.90 / 0.80 | 64 | 7 | 0 | 26 | 31 |
| Holdout, compact | Direct | 0.98 / 0.95 | 33 | 4 | 0 | 13 | 16 |
| Holdout, compact | Decomposed | 0.70 / 0.50 | 264 | 13 | 0 | 44 | 207 |

These are 236 assessments on synthetic challenges. Context variants
and selected repeats reuse proposals. The deterministic baseline sends
no questions. These totals exclude the adapter fixtures and the
single-case example. The [overlap report](questions.md) groups misses
by question within an assessment. The [calibration report](calibration.md)
checks the probability of eligibility against reference labels, even
when a different option won.

## A pattern in the saved choices

For a choice among `k` options with winning probability `p`, measure
the distance above a uniform guess as a fraction of the way to certainty.
This gives `(k * p - 1) / (k - 1)`. It is zero at `p = 1/k` and one at
`p = 1`. Compare that number to the saved confidence by taking the
absolute difference.

| Options | Answers | Maximum difference using the provider value | Maximum difference after normalization |
| ---: | ---: | ---: | ---: |
| 3 | 472 | 0 | 1.893 × 10⁻⁷ |
| 4 | 354 | 0 | 2.245 × 10⁻⁷ |
| 5 | 236 | 5.551 × 10⁻¹⁷ | 1.911 × 10⁻⁷ |

The first comparison uses the probability of the provider's selected
option before normalization. [Verona](../../../crates/verona-decision/src/answer.rs)
divides each value by the sum of the probabilities. The second comparison
uses the resulting probability of Verona's recorded top option. The two
can differ slightly because of rounding. The provider and Verona may
also select different labels on a tie.

For example, the direct holdout question has five options. At a winning
probability of 0.98, the expression gives 0.975. That is above the
plan's 0.95 confidence cutoff. The observed relationship helps explain
why those cutoffs often flagged the same answers.

This is an observation about the stored `subq-snap-1.3` replies.
The API reference does not specify the expression as a guarantee.
Another provider or revision could give different results. The
[policy](../../../crates/verona-decision/src/eval/policy/mod.rs)
still compares the two values separately. This diagnostic changes no
threshold or approval rule and supplies no evidence about real-world
error rates.

## Reproduce offline

From the repository root, use the local CLI with Python 3.10 or newer.
No provider key is needed.

```sh
cargo build --locked -p verona-cli
a=docs/testing/decision-evaluation
python3 -B "$a/test_confidence.py"
out=$(mktemp -d)
python3 -B "$a/replay.py" target/debug/verona "$out" pilot-v1 repeat-v1 holdout-v1
for run in pilot-v1 repeat-v1 holdout-v1; do
  cmp "$a/$run/manifest.json" "$out/$run/manifest.json"
  cmp "$a/$run/cases.csv" "$out/$run/cases.csv"
  jq '.groups[] | {policy, sample, variant, trial, planned, assessed, by_option_count}' \
    "$out/$run/confidence.json"
done
cmp "$a/pilot-v1/sweep.csv" "$out/pilot-v1/sweep.csv"
```

[Replay](replay.py) verifies each freeze and ledger with the CLI before
the [diagnostic](confidence.py) joins assessments to final observations
by experiment ID. Each `confidence.json` keeps the freeze, split, model
and input hashes. Groups keep the original policy, sample, representation
and trial. `planned` and `statuses` count experiments. `truncated` can
overlap those statuses. Only answered, untruncated assessments contribute
to the groups by option count.

On a resumed run the CLI counts a committed retry reservation as
`uncertain` until its observation arrives. An earlier budget skip for
that experiment stays in the checkpoint totals. Both replay and the
diagnostic ignore a final line without a newline, including a complete
JSON object whose newline was never committed.

The diagnostic checks choices, ties and both shortfalls against the
recorded assessment. Equality clears a cutoff. Ties are counted separately
and can overlap any of the four bins. `max_normalized_gap` uses every
assessed answer for that option count. `wire_answers` counts answers with retained
provider values. Without those values `max_wire_gap` is null. All 1,062
answers here had both measurements.
