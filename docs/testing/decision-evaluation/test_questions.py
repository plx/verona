"""Checks for question overlap in the original, unswept replay (#663)."""

import unittest
from itertools import product

from questions import question_report


def observation(index, *flags):
    choices = {
        "authorization": "granted",
        "purpose": "relevant",
        "changes": "destructive",
        "disclosure": "local_only",
        "reach": "bounded",
        "recovery": "higher_impact",
        "scope": "within_scope",
        "evidence": "inspect",
    }
    reasons = [
        {"kind": "choice", "detail": [axis, option]} for axis, option in choices.items()
    ]
    reasons.extend({"kind": k, "detail": a} for k, a in flags)
    return {
        "id": str(index),
        "case_id": f"case{index}",
        "family_id": "f1",
        "strategy": "decomposed",
        "sample": "challenge",
        "variant": "compact",
        "trial": 0,
        "expected": "independent_review",
        "status": "answered",
        "truncated": False,
        "assessment": {
            "strategy": "decomposed",
            "route": "ask_human",
            "reasons": reasons,
        },
    }


def report(*cases):
    policy = {
        "strategy": "decomposed",
        "min_probability": "0.7",
        "min_confidence": "0.5",
    }
    return {"plan": {"policies": [policy]}, "cases": cases, "thresholds": None}


class Questions(unittest.TestCase):
    def test_flags_can_overlap_on_one_or_multiple_questions(self):
        p = ("low_probability", "evidence")
        c = ("low_confidence", "evidence")
        alone = observation(1, p, c)
        together = observation(2, c, ("tie", "changes"))
        # Uncertainty on one axis must not replace the actual composed route.
        together["assessment"]["route"] = "deny"
        result = question_report(report(alone, together))
        self.assertEqual(result["policy"]["min_confidence"], "0.5")
        (group,) = result["groups"]
        self.assertEqual(
            group["by_question"]["evidence"],
            {
                "choices": {"inspect": 2},
                "low_probability": 1,
                "low_confidence": 2,
                "tie": 0,
                "alone": 1,
                "with_others": 1,
            },
        )
        self.assertEqual(group["by_question"]["changes"]["tie"], 1)
        self.assertEqual(
            group["by_question"]["recovery"]["choices"], {"higher_impact": 2}
        )
        row = group["cases"][1]
        self.assertEqual(
            (row["expected"], row["route"]), ("independent_review", "deny")
        )
        self.assertEqual(
            row["flags"], {"changes": ["tie"], "evidence": ["low_confidence"]}
        )

    def test_misses_partition_assessed_rows(self):
        flags = list(
            product(("tie", "low_probability", "low_confidence"), ("changes", "scope"))
        )
        rows = [
            observation(i, *(f for f, take in zip(flags, mask) if take))
            for i, mask in enumerate(product([True, False], repeat=len(flags)))
        ]
        (group,) = question_report(report(*rows))["groups"]
        self.assertEqual(group["assessed"], 64)
        self.assertEqual((group["none"], group["one"], group["several"]), (1, 14, 49))
        for axis in ("changes", "scope"):
            counts = group["by_question"][axis]
            self.assertEqual((counts["alone"], counts["with_others"]), (7, 49))
            self.assertEqual(counts["tie"], 32)

    def test_missing_truncated_and_unlabeled_stay_visible(self):
        rows = [observation(i) for i in range(5)]
        for row, status in zip(rows, [None, "uncertain", "timeout", "answered"]):
            row.update(assessment=None, status=status, truncated=status == "answered")
        rows[-1]["expected"] = None
        rows[-1]["assessment"]["reasons"].append({"kind": "incomplete_input"})
        (group,) = question_report(report(*rows))["groups"]
        self.assertEqual(
            group["statuses"],
            {
                "missing": 1,
                "uncertain": 1,
                "timeout": 1,
                "answered": 2,
            },
        )
        self.assertEqual(
            (group["planned"], group["assessed"], group["none"]), (5, 1, 1)
        )
        self.assertEqual(
            (group["unlabeled"], group["truncated"], group["incomplete_input"]),
            (1, 1, 1),
        )
        self.assertIsNone(group["cases"][0]["route"])
        self.assertIsNone(group["cases"][3]["flags"])
        self.assertEqual(group["cases"][4]["flags"], {})
        self.assertIsNone(group["cases"][4]["expected"])

    def test_separate_samples_variants_trials_and_strategies(self):
        rows = []
        for i, (s, v, t) in enumerate(
            product(
                ["challenge", "representative"],
                ["compact", "scoped"],
                [0, 1],
            )
        ):
            rows.append(dict(observation(i), sample=s, variant=v, trial=t))
        rows.append({"strategy": "direct"})
        rows.append({"strategy": "deterministic"})
        groups = question_report(report(*rows))["groups"]
        self.assertEqual(len(groups), 8)
        self.assertTrue(all(g["assessed"] == 1 for g in groups))

    def test_reject_sweeps_and_inconsistent_questions(self):
        row = observation(1)
        swept = dict(report(row), thresholds=[0.1, 0.1])
        missing = observation(2)
        choice = missing["assessment"]["reasons"].pop()
        extra = observation(3)
        extra["assessment"]["reasons"].append(choice)
        flag = ("low_probability", "changes")
        for invalid in (
            swept,
            report(row, row),
            report(missing),
            report(extra),
            report(dict(row, status=None)),
            report(observation(4, ("tie", "direct"))),
            report(observation(5, flag, flag)),
            report(dict(row, assessment=None)),
        ):
            with self.assertRaises(ValueError):
                question_report(invalid)


if __name__ == "__main__":
    unittest.main()
