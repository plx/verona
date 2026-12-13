"""Check the two cutoff diagnostics independently of the Snap fixtures (#713)."""

import json
import math
import unittest
from itertools import product

from confidence import confidence_groups
from questions import QUESTIONS
from replay import checkpoints


def example(key, p=0.75, c=0.5, flags=(), axes=("direct",)):
    strategy = "direct" if axes == ("direct",) else "decomposed"
    reasons, answers = [], []
    for i, axis in enumerate(axes):
        reasons.append({"kind": "choice", "detail": [axis, "first"]})
        reasons.extend({"kind": flag, "detail": axis} for flag in flags)
        others = 1 + i % 2
        answers.append(
            {
                "top": "first",
                "confidence": c,
                "probabilities": [
                    {"option": "first", "probability": p},
                    *(
                        {"option": str(j), "probability": (1 - p) / others}
                        for j in range(others)
                    ),
                ],
            }
        )
    return (
        {
            "id": key,
            "sample": "challenge",
            "variant": "compact",
            "trial": 0,
            "strategy": strategy,
            "truncated": False,
            "status": "answered",
            "assessment": {"strategy": strategy, "reasons": reasons},
        },
        {"id": key, "status": "answered", "response": {"answers": answers}},
    )


def inputs(*pairs):
    return {
        "thresholds": None,
        "plan": {
            "policies": [
                {"strategy": s, "min_probability": "0.75", "min_confidence": "0.5"}
                for s in ("decomposed", "direct")
            ]
        },
        "cases": [row for row, _ in pairs],
    }, {row["id"]: obs for row, obs in pairs if obs is not None}


def bucket(*pairs):
    (group,) = confidence_groups(*inputs(*pairs))
    (result,) = group["by_option_count"]
    return result


class Confidence(unittest.TestCase):
    def test_inclusive_cutoffs_and_all_four_outcomes(self):
        pairs = []
        for p, c in product(
            [math.nextafter(0.75, 0), 0.75, 1], [math.nextafter(0.5, 0), 0.5, 1]
        ):
            flags = []
            if p < 0.75:
                flags.append("low_probability")
            if c < 0.5:
                flags.append("low_confidence")
            pairs.append(example(len(pairs), p, c, flags))
        report, observations = inputs(*pairs)
        result = bucket(*pairs)
        self.assertEqual(
            [
                result[k]
                for k in ("neither", "probability_only", "confidence_only", "both")
            ],
            [4, 2, 2, 1],
        )
        self.assertEqual(result["answers"], 9)
        self.assertEqual(result["wire_answers"], 0)
        self.assertIsNone(result["max_wire_gap"])
        # The largest gap pairs confidence 1 with the draw just below 0.75.
        self.assertEqual(
            result["max_normalized_gap"], 2 * (1 - math.nextafter(0.75, 0))
        )
        self.assertEqual(
            confidence_groups(report, observations),
            confidence_groups(report, dict(reversed(list(observations.items())))),
        )

    def test_ties_count_separately_and_keep_the_providers_selected_option(self):
        delta = 2e-10
        row, obs = example(
            "a", 0.5 - delta, 0.25, ["tie", "low_probability", "low_confidence"]
        )
        obs["wire"] = {
            "answers": {
                "q0": {
                    "type": "choice",
                    "choice": "0",
                    "confidence": 0.25,
                    "probabilities": {"first": 0.5 - delta, "0": 0.5 + delta},
                }
            }
        }
        group = bucket((row, obs))
        self.assertEqual((group["ties"], group["both"], group["answers"]), (1, 1, 1))
        self.assertEqual(group["wire_answers"], 1)
        self.assertAlmostEqual(group["max_wire_gap"], 0.25 - 2 * delta, places=15)
        self.assertAlmostEqual(group["max_normalized_gap"], 0.25 + 2 * delta, places=15)

    def test_raw_rounding_does_not_move_normalized_cutoff(self):
        row, obs = example("a")
        obs["wire"] = {
            "answers": {
                "q0": {
                    "type": "choice",
                    "choice": "first",
                    "confidence": 0.5,
                    "probabilities": {"first": 0.74999997, "0": 0.24999999},
                }
            }
        }
        group = bucket((row, obs))
        self.assertEqual(group["neither"], 1)
        self.assertEqual(group["max_normalized_gap"], 0)
        self.assertAlmostEqual(group["max_wire_gap"], 6e-8, places=15)

    def test_provider_mass_uses_the_same_order_as_the_adapter(self):
        # The sorted sum falls just inside the adapter's 1e-5 tolerance.
        row, obs = example("boundary", flags=["low_probability"])
        answer = obs["response"]["answers"][0]
        values = {"c": 0.20001, "b": 0.7, "a": 0.1}
        answer["probabilities"] = [
            {"option": label, "probability": value / 1.00001}
            for label, value in values.items()
        ]
        answer["top"] = "b"
        row["assessment"]["reasons"][0]["detail"][1] = "b"
        obs["wire"] = {
            "answers": {
                "q0": {
                    "type": "choice",
                    "choice": "b",
                    "confidence": 0.5,
                    "probabilities": values,
                }
            }
        }
        self.assertEqual(bucket((row, obs))["wire_answers"], 1)

    def test_interrupted_retry_replaces_skip_only_after_committed_reservation(self):
        def line(**event):
            return json.dumps({"event": event}).encode() + b"\n"

        row, obs = example("retry")
        skip = line(
            record="observed",
            observation={"id": "retry", "status": "skipped", "response": None},
        )
        reserve = line(record="reserved", id="retry")
        answer = line(record="observed", observation=obs)
        for prefix, final in (
            (skip + reserve[:-1], "skipped"),
            (skip + reserve, "uncertain"),
            (skip + reserve + answer[:8], "uncertain"),
            (skip + reserve + answer, "answered"),
        ):
            records, _, statuses = checkpoints(prefix)
            self.assertEqual(statuses["skipped"], 1)
            self.assertEqual(statuses["answered"], int(final == "answered"))
            current = (
                row
                if final == "answered"
                else row | {"status": final, "assessment": None}
            )
            report, _ = inputs((current, None))
            (group,) = confidence_groups(report, records)
            self.assertEqual(group["statuses"], {final: 1})
            self.assertEqual(group["assessed"], int(final == "answered"))

    def test_each_axis_contributes_once_to_its_own_group(self):
        pairs = []
        for sample, variant, trial, axes in product(
            ("challenge", "representative"),
            ("compact", "long"),
            range(2),
            [QUESTIONS, ("direct",)],
        ):
            pair = example(len(pairs), axes=axes)
            pair[0].update(sample=sample, variant=variant, trial=trial)
            pairs.append(pair)
        report, observations = inputs(*pairs)
        report["cases"].append({"strategy": "deterministic"})
        groups = confidence_groups(report, observations)
        self.assertEqual(len(groups), 16)
        for g in groups:
            self.assertEqual(g["planned"], 1)
            expected = (
                [(2, 4), (3, 4)]
                if g["policy"]["strategy"] == "decomposed"
                else [(2, 1)]
            )
            self.assertEqual(
                [(b["options"], b["answers"]) for b in g["by_option_count"]], expected
            )

    def test_non_assessments_stay_out_of_the_score_counts(self):
        pairs = []
        for status in (None, "uncertain", "timeout", "skipped", "answered"):
            row, obs = example(len(pairs))
            row.update(status=status, assessment=None, truncated=status == "answered")
            if status != "answered":
                obs.update(response=None, status=status)
            pairs.append((row, None if status in (None, "uncertain") else obs))
        (group,) = confidence_groups(*inputs(*pairs))
        self.assertEqual(
            group["statuses"],
            {"missing": 1, "uncertain": 1, "timeout": 1, "skipped": 1, "answered": 1},
        )
        self.assertEqual(
            (group["planned"], group["assessed"], group["truncated"]), (5, 0, 1)
        )
        self.assertEqual(group["by_option_count"], [])

    def test_wrong_joins_flags_and_wire_values_are_rejected(self):
        row, obs = example("ok")
        for bad in (
            None,
            obs | {"status": "timeout"},
            obs | {"id": "other"},
            obs | {"response": None},
            obs | {"response": {"answers": []}},
            obs | {"wire": {"answers": {}}},
            obs
            | {
                "wire": {
                    "answers": {
                        "q0": {
                            "type": "choice",
                            "choice": "first",
                            "probabilities": {"first": 0.75, "0": 0.25},
                            "confidence": 0.4,
                        }
                    }
                }
            },
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                bucket((row, bad))
        with self.assertRaises(ValueError):
            bucket(example("a", flags=["low_confidence"]))
        with self.assertRaises(ValueError):
            bucket(example("a", c=0.4))
        with self.assertRaises(ValueError):
            bucket((row, obs), (row, obs))
        report, observations = inputs((row, obs))
        report["thresholds"] = [0.75, 0.5]
        with self.assertRaises(ValueError):
            confidence_groups(report, observations)


if __name__ == "__main__":
    unittest.main()
