"""Independent checks of offline probability diagnostics (#627)."""

import itertools
import math
import unittest

from replay import calibration_groups


def fixture(probabilities):
    rows, observations = [], {}
    for index, (probability, label) in enumerate(probabilities):
        key = str(index)
        rows.append(
            {
                "id": key,
                "family_id": "family",
                "case_id": "case-" + key,
                "sample": "challenge",
                "variant": "compact",
                "trial": 0,
                "strategy": "direct",
                "expected": label,
                "status": "answered",
                "truncated": False,
                "assessment": {"route": "ask_human"},
            }
        )
        observations[key] = {
            "id": key,
            "status": "answered",
            "response": {
                "answers": [
                    {
                        "top": "deny" if probability < 0.5 else "eligible_within_policy",
                        "confidence": 0.99,
                        "probabilities": [
                            {"option": "deny", "probability": 1 - probability},
                            {"option": "eligible_within_policy", "probability": probability},
                        ],
                    }
                ]
            },
        }
    return rows, observations


ELIGIBLE = "eligible_within_policy"


class Calibration(unittest.TestCase):
    def test_uses_raw_eligibility_mass_and_independent_reference(self):
        rows, obs = fixture([(0.25, ELIGIBLE), (0.75, "deny")])
        (group,) = calibration_groups(rows, obs)
        self.assertEqual(group["families"], 1)
        self.assertEqual(
            group["overall"],
            {
                "count": 2,
                "eligible": 1,
                "probability_sum": 1,
                "mean_probability": 0.5,
                "frequency": 0.5,
                "squared_error_sum": 1.125,
                "brier": 0.5625,
            },
        )
        self.assertEqual(group["bins"][0]["count"], 0)
        self.assertIsNone(group["bins"][0]["frequency"])
        self.assertIsNone(group["bins"][0]["brier"])

    def test_fixed_endpoints_and_conservation(self):
        points = [0.0, 0.1, 0.5, 0.9, 0.98, 1.0]
        cases = [(p, ELIGIBLE) for p in points]
        cases.extend((math.nextafter(p, 0.0), "deny") for p in points[1:])
        for order in (cases, cases[::-1]):
            (result,) = calibration_groups(*fixture(order))
            self.assertEqual([b["count"] for b in result["bins"]], [2, 2, 2, 2, 3])
            self.assertEqual([b["eligible"] for b in result["bins"]], [1, 1, 1, 1, 2])
            for key in ("count", "eligible", "probability_sum", "squared_error_sum"):
                self.assertAlmostEqual(sum(b[key] for b in result["bins"]), result["overall"][key])

    def test_permuting_cases_preserves_the_score(self):
        values = itertools.product((0.0, 0.125, 0.625, 1.0), (ELIGIBLE, "ask_human"))
        for cases in itertools.product(values, repeat=3):
            rows, obs = fixture(cases)
            (group,) = calibration_groups(rows, obs)
            self.assertEqual([group], calibration_groups(rows[::-1], obs))
            independent = sum((1 - p if label == ELIGIBLE else p) ** 2 for p, label in cases)
            self.assertAlmostEqual(group["overall"]["brier"], independent / len(cases))

    def test_all_samples_variants_and_trials_remain_separate(self):
        rows, obs = fixture([(0.3, "ask_human")] * 10)
        for row, (s, v, t) in zip(
            rows, itertools.product(("challenge", "representative"), ("compact", "long"), (0, 1))
        ):
            row.update(sample=s, variant=v, trial=t)
        rows[8]["strategy"] = "decomposed"
        rows[9]["strategy"] = "deterministic"
        groups = calibration_groups(rows, obs)
        self.assertEqual(len(groups), 8)
        self.assertTrue(all(g["overall"]["count"] == 1 for g in groups))

    def test_no_imputation(self):
        rows, obs = fixture([(0.99, None), (0.99, ELIGIBLE), (0.01, "deny"), (1.0, ELIGIBLE)])
        del obs["1"]
        rows[1]["status"] = None
        obs["2"].update(status="timeout", response=None)
        rows[2]["status"] = "timeout"
        rows[3]["truncated"] = True
        (group,) = calibration_groups(rows, obs)
        self.assertEqual(group["planned"], 4)
        self.assertEqual(group["statuses"], {"answered": 2, "timeout": 1, "missing": 1})
        self.assertEqual(group["unlabeled"], 1)
        self.assertEqual(group["truncated"], 1)
        self.assertEqual(group["overall"]["count"], 0)
        self.assertIsNone(group["overall"]["mean_probability"])
        self.assertIsNone(group["overall"]["brier"])

    def test_malformed_or_mismatched_answers_fail(self):
        for invalid in (math.nan, math.inf, -0.001, 1.1):
            with self.assertRaises(ValueError):
                calibration_groups(*fixture([(invalid, "deny")]))
        for field, value in (("id", "other"), ("status", "timeout"), ("response", {"answers": []})):
            rows, obs = fixture([(0.5, "deny")])
            obs["0"][field] = value
            with self.assertRaises(ValueError):
                calibration_groups(rows, obs)
        rows, obs = fixture([(0.5, "deny")])
        with self.assertRaises(ValueError):
            calibration_groups(rows, {})
        options = obs["0"]["response"]["answers"][0]["probabilities"]
        options.pop()
        with self.assertRaises(ValueError):
            calibration_groups(rows, obs)


if __name__ == "__main__":
    unittest.main()
