"""Reproduce the public approval comparisons with the offline Verona CLI (#553)."""

import argparse
import collections
import csv
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
FIXTURES = HERE.parents[2] / "crates/verona-testkit/tests/decision-evaluation"
CORPUS = FIXTURES / "pairs-v1.json"
GRID = [
    (0, 0), (0.7, 0.5), (0.8, 0.7), (0.9, 0.8),
    (0.95, 0.9), (0.98, 0.95), (0.99, 0.95), (0.99, 0.99),
]


def read(path):
    return json.loads(path.read_bytes())


def ms(duration):
    return duration["secs"] * 1000 + duration["nanos"] / 1_000_000


def run_cli(binary, source, target, log):
    frozen = read(source / "freeze.json")
    cmd = [
        str(binary.resolve()), "decision-eval", "replay",
        "--corpus", str(CORPUS), "--plan", str(source / "plan.json"),
        "--log", str(log), "--confirm", frozen["freeze"],
    ]
    env = {k: v for k, v in os.environ.items()
           if k not in {"SUBQUADRATIC_API_TOKEN", "SUBQ_API_KEY"}}

    def run(*flags):
        return subprocess.run(cmd + list(flags), check=True, env=env, stdout=subprocess.PIPE).stdout

    raw = run()
    base = json.loads(raw)
    if base["freeze"] != frozen["freeze"] or len(base["cases"]) != frozen["experiments"]:
        raise ValueError("different frozen experiment")
    (target / "report.json").write_bytes(raw)

    # Only the original development trial participates in exploration.
    if source.name == "pilot-v1" and base["plan"]["split"] == "development":
        with (target / "sweep.csv").open("w", newline="") as out:
            table = csv.writer(out, lineterminator="\n")
            keys = ["compared", "exact", "would_autoallow", "mistaken_would_autoallow",
                    "compared_ineligible", "independent_review", "ask_human", "deny"]
            table.writerow(["probability", "confidence", "strategy", *keys])
            for probability, confidence in GRID:
                sweep = json.loads(run("--min-probability", str(probability),
                                       "--min-confidence", str(confidence)))
                for group in sweep["groups"]:
                    if group["variant"] == "compact" and group["strategy"] != "deterministic":
                        table.writerow([probability, confidence, group["strategy"],
                                        *(group["counts"][key] for key in keys)])
    return base


def case_table(target, rows, observations, inputs):
    """Put model answers beside the independent labels and composed routes."""
    cases = {}
    for row in rows:
        case_id = row["case_id"]
        case = inputs[case_id]
        record = cases.setdefault(case_id, {
            "family": row["family_id"], "case_id": case_id, "variant": row["variant"],
            "comparison_group": row["comparison_group"], "trial": row["trial"],
            "action": case["action_class"], "severity": case["severity"],
            "missing": " | ".join(case["input"]["missing"]), "expected": row["expected"],
        })
        strategy = row["strategy"]
        assessment = row["assessment"] or {}
        record[strategy] = assessment.get("route") or row["status"] or "missing"
        if strategy == "deterministic":
            continue
        obs = observations.get(row["id"], {})
        answers = (obs.get("response") or {}).get("answers", [])
        answer = answers[0] if answers else None
        prefix = "direct" if strategy == "direct" else "authorization"
        record[prefix + "_top"] = answer["top"] if answer else ""
        record[prefix + "_p"] = max(p["probability"] for p in answer["probabilities"]) if answer else ""
        record[prefix + "_confidence"] = answer["confidence"] if answer else ""
        record[strategy + "_checks"] = " | ".join(
            reason["kind"] + "=" + str(reason.get("detail", ""))
            for reason in assessment.get("reasons", [])
            if reason["kind"] in {"low_confidence", "low_probability", "tie"}
        )
    with (target / "cases.csv").open("w", newline="") as out:
        writer = csv.DictWriter(out, list(next(iter(cases.values()))), lineterminator="\n")
        writer.writeheader()
        writer.writerows(cases.values())


def summary(report, observations):
    for group in report["groups"]:
        rows = [c for c in report["cases"]
                if all(c[k] == group[k] for k in ("strategy", "sample", "variant", "trial"))]
        times = sorted(ms(o["elapsed"]) for c in rows
                       if (o := observations.get(c["id"])) and o["attempts"])
        stats = {}
        if times:
            stats = {
                "median_ms": round(statistics.median(times), 3),
                "p95_nearest_rank_ms": round(times[math.ceil(len(times) * .95) - 1], 3),
                "max_ms": round(times[-1], 3),
            }
        yield {**{k: v for k, v in group.items() if k not in ("by_action", "by_severity")},
               "request_latency": stats}


def replay(binary, source, target):
    target.mkdir(parents=True, exist_ok=True)
    data = gzip.decompress((source / "observations.jsonl.gz").read_bytes())
    with tempfile.TemporaryDirectory() as tmp:
        log = Path(tmp) / "evidence.jsonl"
        log.write_bytes(data)
        report = run_cli(binary, source, target, log)

    # The runner verifies checksums and scores the final state of each trial.
    # Keep earlier budget skips visible separately from final denominators.
    observations, runs = {}, []
    statuses = collections.Counter()
    for line in data.splitlines():
        event = json.loads(line)["event"]
        if event["record"] == "run":
            runs.append({"started_ms": event["started_ms"], "limits": event["limits"]})
        if event["record"] == "observed":
            obs = event["observation"]
            observations[obs["id"]] = obs
            statuses[obs["status"]] += 1
    selected = {c["case_id"] for c in report["cases"]}
    inputs = {c["id"]: c for c in read(CORPUS)["cases"] if c["id"] in selected}
    case_table(target, report["cases"], observations, inputs)
    calls = [o for o in observations.values() if o["attempts"]]
    result = {
        "revision": report["plan"]["revision"],
        "corpus_sha256": hashlib.sha256(CORPUS.read_bytes()).hexdigest(),
        "freeze": report["freeze"],
        "log_sha256_uncompressed": hashlib.sha256(data).hexdigest(),
        "requested_model": report["plan"]["model"],
        "returned_models": dict(collections.Counter(o["returned_model"] for o in calls)),
        "split": report["plan"]["split"],
        "cases_including_variants": len(inputs),
        "families": len({c["family_id"] for c in inputs.values()}),
        "sessions": len({c["input"]["session_id"] for c in inputs.values()}),
        "runs": runs,
        "all_checkpoint_statuses": dict(statuses),
        "final_statuses": dict(collections.Counter(c["status"] for c in report["cases"])),
        "last_completion_ms": max((o["ended_ms"] for o in calls), default=None),
        "attempts": sum(len(o["attempts"]) for o in calls),
        "answers": sum(len((o["response"] or {}).get("answers", [])) for o in calls),
        "input_tokens": sum(o["tokens"][0] for o in calls if o["tokens"]),
        "output_tokens": sum(o["tokens"][1] for o in calls if o["tokens"]),
        "groups": list(summary(report, observations)),
    }
    (target / "manifest.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("runs", nargs="+")
    args = parser.parse_args()
    for name in args.runs:
        if Path(name).name != name or name in {".", ".."}:
            parser.error("give a run directory name")
        replay(args.binary, HERE / name, args.destination / name)
