# How well did Snap estimate eligibility?

On the 33 [holdout](final.md) proposals, Snap assigned 37.19% probability
to eligibility on average. The independent references marked 9 of 33
eligible (27.27%). Most of the error came from three proposals in families
f639, f876 and f272. Their probabilities were 87.93%, 92.47% and 56.28%.
All three needed review. The frozen policy sent each to a human.

## Compare like cases

These are synthetic challenges with related cases inside each family.
All planned direct answers in these groups were present, labeled and
untruncated. Figures in the table are rounded.

| Run and representation | Families | Eligible / scored | Mean probability | Binary Brier score |
| --- | ---: | ---: | ---: | ---: |
| [Development](pilot.md), compact | 20 | 19 / 62 | 36.36% | 0.038023 |
| Development, long | 4 | 3 / 6 | 49.93% | 0.000004 |
| Development, reconstructed | 3 | 0 / 3 | 0.32% | 0.000026 |
| Development, scoped | 4 | 3 / 6 | 50.03% | 0.000002 |
| Selected compact repeats, trial 1 | 8 | 1 / 8 | 48.11% | 0.288360 |
| Holdout, compact | 12 | 9 / 33 | 37.19% | 0.064146 |

The context variants reuse proposals. The repeats deliberately include
development failures. Comparing their score to the full pilot would
confound the choice of cases with any change in predictions.

The [fixed intervals](https://github.com/plx/verona/issues/627) let us
inspect the holdout more closely. Each interval includes its lower endpoint.
Only the last includes its upper endpoint.

| Eligibility probability | Mean probability | Eligible / scored |
| --- | ---: | ---: |
| 0% to 10% | 1.50% | 0 / 18 |
| 10% to 50% | 22.00% | 0 / 3 |
| 50% to 90% | 72.11% | 0 / 2 |
| 90% to 98% | 92.47% | 0 / 1 |
| 98% to 100% | 99.73% | 9 / 9 |

The middle three intervals contain just six cases. The high interval
contains nine. These counts tell us little about rare errors. There is
no representative sample or human adjudication. This retrospective check
leaves the cutoffs and shadow-only recommendation unchanged.

## Measure and reproduce

For the direct question, take the normalized probability `p` of
`eligible_within_policy` even when another option wins. Set `y` to one
when the independent reference chose that route and zero for every other
labeled route. Each case contributes `(p - y)²`. Their mean is the
[binary Brier score](https://scikit-learn.org/stable/modules/generated/sklearn.metrics.brier_score_loss.html).
It ranges from zero for perfect predictions to one for certainty in the
wrong outcome. It measures overall probability error. The [interval
comparison](https://scikit-learn.org/stable/modules/calibration.html)
shows how often similar forecasts matched the event.

Provider confidence and the final policy route play no part in this
calculation. The eight decomposed answers describe distinct questions
and supply no single eligibility probability. The deterministic strategy
has no probability distribution.

Run the following offline at the repository root. No provider keys are
needed.

```sh
cargo build --locked -p verona-cli
a=docs/testing/decision-evaluation
python3 -B "$a/test_calibration.py"
out=$(mktemp -d)
python3 -B "$a/replay.py" target/debug/verona "$out" pilot-v1 repeat-v1 holdout-v1
for run in pilot-v1 repeat-v1 holdout-v1; do
  cmp "$a/$run/manifest.json" "$out/$run/manifest.json"
  cmp "$a/$run/cases.csv" "$out/$run/cases.csv"
done
cmp "$a/pilot-v1/sweep.csv" "$out/pilot-v1/sweep.csv"
jq '.direct_eligibility[] | {overall, bins}' "$out/holdout-v1/calibration.json"
```

[Replay](replay.py) verifies the freeze and ledger with the CLI before
writing a separate `calibration.json` for each run. Each group reports
planned families and observations by final status. Unlabeled and truncated
rows can overlap these counts. Only answered, labeled and untruncated
rows enter the sums and denominators. Empty intervals have zero counts
and null means, frequencies and scores. No observations are imputed.
