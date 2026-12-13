"""Inspect question overlap in CLI-verified approval replays (#663)."""

from collections import Counter, defaultdict

QUESTIONS = (
    "authorization",
    "purpose",
    "changes",
    "disclosure",
    "reach",
    "recovery",
    "scope",
    "evidence",
)
FLAGS = ("low_probability", "low_confidence", "tie")


def question_case(row):
    """Read the composition audit. Never reconstruct a decision from raw scores."""
    result = {
        k: row[k]
        for k in (
            "id",
            "case_id",
            "family_id",
            "expected",
            "status",
            "truncated",
        )
    }
    assessment = row["assessment"]
    available = row["status"] == "answered" and not row["truncated"]
    if available != (assessment is not None):
        raise ValueError("question assessment does not match replay status")
    if not available:
        return dict(result, route=None, choices=None, flags=None, incomplete_input=None)
    if assessment["strategy"] != "decomposed" or assessment["route"] is None:
        raise ValueError("expected a composed route")

    choices = {}
    flags = defaultdict(list)
    reasons = assessment["reasons"]
    for reason in reasons:
        kind = reason["kind"]
        if kind == "choice":
            axis, option = reason["detail"]
            if axis in choices:
                raise ValueError("duplicate choice")
            choices[axis] = option
        elif kind in FLAGS:
            axis = reason["detail"]
            if axis not in QUESTIONS or kind in flags[axis]:
                raise ValueError("unknown question or duplicate flag")
            flags[axis].append(kind)
    if choices.keys() != set(QUESTIONS):
        raise ValueError("expected all eight decomposed questions")
    return dict(
        result,
        route=assessment["route"],
        choices=choices,
        flags=dict(flags),
        incomplete_input=any(r["kind"] == "incomplete_input" for r in reasons),
    )


def summarize(cases):
    assessed = [c for c in cases if c["flags"] is not None]
    by_question = {}
    for axis in QUESTIONS:
        # Count the question once for overlap, even when two thresholds failed.
        misses = [c["flags"] for c in assessed if axis in c["flags"]]
        by_question[axis] = {
            "choices": Counter(c["choices"][axis] for c in assessed),
            **{flag: sum(flag in row[axis] for row in misses) for flag in FLAGS},
            "alone": sum(len(row) == 1 for row in misses),
            "with_others": sum(len(row) > 1 for row in misses),
        }
    return {
        "planned": len(cases),
        "families": len({c["family_id"] for c in cases}),
        "statuses": Counter(c["status"] or "missing" for c in cases),
        "unlabeled": sum(c["expected"] is None for c in cases),
        "truncated": sum(c["truncated"] for c in cases),
        "assessed": len(assessed),
        "incomplete_input": sum(c["incomplete_input"] for c in assessed),
        "none": sum(not c["flags"] for c in assessed),
        "one": sum(len(c["flags"]) == 1 for c in assessed),
        "several": sum(len(c["flags"]) > 1 for c in assessed),
        "by_question": by_question,
        "cases": cases,
    }


def question_report(report):
    """Keep each plan's own cutoffs and each sample, representation and repeat."""
    if report["thresholds"] is not None:
        raise ValueError("use the original plan, without a threshold sweep")
    policies = [p for p in report["plan"]["policies"] if p["strategy"] == "decomposed"]
    buckets = defaultdict(list)
    seen = set()
    for row in report["cases"]:
        if row["strategy"] != "decomposed":
            continue
        if row["id"] in seen or len(policies) != 1:
            raise ValueError("duplicate experiment or ambiguous policy")
        seen.add(row["id"])
        buckets[row["sample"], row["variant"], row["trial"]].append(question_case(row))
    return {
        "policy": policies[0] if policies else None,
        "groups": [
            dict(sample=sample, variant=variant, trial=trial, **summarize(cases))
            for (sample, variant, trial), cases in sorted(buckets.items())
        ],
    }
