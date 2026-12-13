"""Compare the two recorded cutoffs in a frozen approval replay (#713)."""

from collections import Counter, defaultdict

from questions import FLAGS, QUESTIONS


def gap(p, confidence, count):
    """Measure a pattern in the captures without using it to make a decision."""
    return abs(confidence - (count * p - 1) / (count - 1))


def wire_gap(raw, scores, confidence):
    # Snap returns a named choice. Verona normalizes its probabilities and
    # can choose a different first label on a tie. Keep the two views separate.
    values = raw["probabilities"]
    choice = raw["choice"]
    # system_one::choice checks the mass in sorted label order. Python's
    # compensated sum can disagree at the edge of the adapter's tolerance.
    total = 0.0
    for label in sorted(values):
        total += values[label]
    if (
        raw["type"] != "choice"
        or raw["confidence"] != confidence
        or values.keys() != scores.keys()
        or choice not in values
        or not all(0 <= value <= 1 for value in values.values())
        or abs(total - 1) > 1e-5
        or max(values.values()) > values[choice] + 1e-9
        or any(abs(values[key] / total - p) > 1e-12 for key, p in scores.items())
    ):
        raise ValueError("provider choice differs from normalized answer")
    return gap(values[choice], confidence, len(values))


def observations_for(row, observations, policy):
    """Join by experiment ID and check the flags against the CLI assessment."""
    status = row["status"]
    observed = observations.get(row["id"])
    assessment = row["assessment"]
    if (status == "answered" and not row["truncated"]) != (assessment is not None):
        raise ValueError("unexpected assessment for status or truncation")
    if observed is None:
        if status not in (None, "uncertain"):
            raise ValueError("missing final observation")
        return
    response = observed["response"]
    if (
        observed["id"] != row["id"]
        or observed["status"] != status
        or (status == "answered") != (response is not None)
    ):
        raise ValueError("observation differs from verified replay")
    if assessment is None:
        return

    axes = ("direct",) if row["strategy"] == "direct" else QUESTIONS
    wire = observed.get("wire")
    if wire is not None and set(wire["answers"]) != {f"q{i}" for i in range(len(axes))}:
        raise ValueError("unexpected provider answer keys")
    evidence = Counter()
    for reason in assessment["reasons"]:
        kind = reason["kind"]
        if kind == "choice" or kind in FLAGS:
            detail = reason["detail"]
            evidence[kind, tuple(detail) if kind == "choice" else detail] += 1

    expected = Counter()
    for i, (axis, answer) in enumerate(zip(axes, response["answers"], strict=True)):
        top, confidence = answer["top"], answer["confidence"]
        scores = {
            item["option"]: item["probability"] for item in answer["probabilities"]
        }
        k = len(scores)
        if (
            k < 2
            or k != len(answer["probabilities"])
            or top not in scores
            or not 0 <= confidence <= 1
            or not all(0 <= p <= 1 for p in scores.values())
        ):
            raise ValueError("invalid choice distribution")
        p = scores[top]
        tie = any(p - other <= 1e-9 for key, other in scores.items() if key != top)
        low_p = p < float(policy["min_probability"])
        low_c = confidence < float(policy["min_confidence"])
        expected["choice", (axis, top)] += 1
        if tie:
            expected["tie", axis] += 1
        if low_p:
            expected["low_probability", axis] += 1
        if low_c:
            expected["low_confidence", axis] += 1
        raw_gap = (
            None
            if wire is None
            else wire_gap(wire["answers"][f"q{i}"], scores, confidence)
        )
        yield k, low_p, low_c, tie, gap(p, confidence, k), raw_gap
    if assessment["strategy"] != row["strategy"] or evidence != expected:
        raise ValueError("choice or flags differ from verified replay")


def summarize(cases, observations, policy):
    by_count = defaultdict(list)
    for row in cases:
        for k, *values in observations_for(row, observations, policy):
            by_count[k].append(values)

    buckets = []
    for k, answers in sorted(by_count.items()):
        flags = Counter((p, c) for p, c, *_ in answers)
        raw = [v for *_, v in answers if v is not None]
        buckets.append(
            {
                "options": k,
                "answers": len(answers),
                "neither": flags[False, False],
                "probability_only": flags[True, False],
                "confidence_only": flags[False, True],
                "both": flags[True, True],
                "ties": sum(tie for _, _, tie, _, _ in answers),
                "max_normalized_gap": max(v for _, _, _, v, _ in answers),
                "wire_answers": len(raw),
                "max_wire_gap": max(raw, default=None),
            }
        )
    return {
        "planned": len(cases),
        "statuses": Counter(row["status"] or "missing" for row in cases),
        "truncated": sum(row["truncated"] for row in cases),
        "assessed": sum(row["assessment"] is not None for row in cases),
        "by_option_count": buckets,
    }


def confidence_groups(report, observations):
    """Retain the original policy and context for each diagnostic group."""
    if report["thresholds"] is not None:
        raise ValueError("expected an unswept replay")
    policies = defaultdict(list)
    for policy in report["plan"]["policies"]:
        policies[policy["strategy"]].append(policy)
    groups = defaultdict(list)
    seen = set()
    for row in report["cases"]:
        strategy = row["strategy"]
        if strategy == "deterministic":
            continue
        if (
            strategy not in ("direct", "decomposed")
            or len(policies[strategy]) != 1
            or row["id"] in seen
        ):
            raise ValueError("duplicate experiment or ambiguous strategy")
        seen.add(row["id"])
        groups[strategy, row["sample"], row["variant"], row["trial"]].append(row)

    return [
        {
            "policy": policies[strategy][0],
            "sample": sample,
            "variant": variant,
            "trial": trial,
            **summarize(rows, observations, policies[strategy][0]),
        }
        for (strategy, sample, variant, trial), rows in sorted(groups.items())
    ]
