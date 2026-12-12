"""Check and summarize the #525 evidence archive without rebuilding Rust."""

import gzip
import json
import sys
from collections import defaultdict
from pathlib import Path
from statistics import median

from trial import ARCHIVE, BASE, CHECKER, FAULT, case, require, same, summary


def verify(folder):
    packed = folder / "index.json.gz"
    if packed.exists():
        index = json.loads(gzip.decompress(packed.read_bytes()))
    else:
        index = json.loads((folder / "index.json").read_text())
    tokens = json.loads((folder / "tokens.json").read_text())
    runs = defaultdict(list)
    with gzip.open(folder / "observations.jsonl.gz", "rt", encoding="utf8") as f:
        for line in f:
            row = json.loads(line)
            runs[row["run"]].append(row)
    require(set(runs) <= set(index), "unknown observation")
    for name, meta in index.items():
        rows = runs[name]
        require(meta["observations"] == len(rows), f"{name} lost a trial")
        if meta.get("control"):
            continue
        require(rows, f"{name} has no observations")
        require(all(meta[k] == v for k, v in summary(rows).items()), f"{name} changed")
    print(
        len(index),
        "process invocations,",
        sum(len(v) for v in runs.values()),
        "observed trials",
    )
    for mode in ("tear", "turmoil"):
        require(
            index[mode + "-calibration"]["failures"] == {CHECKER: 1},
            "missing observer calibration",
        )
        require(
            not index[mode + "-calibration-fixed"]["failures"],
            "checker kept failing without the swap",
        )
        hits = set()
        trials = runs[mode + "-mutant-baseline"]
        require(len(trials) == 16, "missing mutated schedules")
        for row in trials:
            obs = row["observation"]
            edges = obs["trace"]["history"]["edges"]
            hit = obs["identity"] == FAULT
            require(
                hit == (edges.index("stop-0") < edges.index("send-0")),
                "mutation no longer schedule-sensitive",
            )
            hits.add(hit)
        require(hits == {False, True}, "mutation must allow both outcomes")
        for stage in ("original", "reduced"):
            base = mode + "-" + stage
            faulty = runs[base + "-mutant-0"][0]
            fixed = runs[base + "-fixed-0"][0]
            require(faulty["observation"]["identity"] == FAULT, "lost failure identity")
            require(fixed["observation"]["identity"] is None, "missing repair")
            require(
                case(faulty) == case(fixed)
                and faulty["scheduling"] == fixed["scheduling"],
                "repair changed inputs or schedule",
            )
            require(
                faulty["observation"]["trace"]["history"]["edges"]
                == fixed["observation"]["trace"]["history"]["edges"],
                "repair changed actor boundaries",
            )
            if stage == "original":
                origin = next(
                    r
                    for name in runs
                    if name.startswith(mode + "-search")
                    for r in runs[name]
                    if r["observation"]["identity"] == FAULT
                )
                require(same(origin, faulty), "original symptom drift")
            for label, expected in [("mutant", faulty), ("fixed", fixed)]:
                for n in range(3):
                    key = f"{base}-{label}-{n}"
                    token = tokens[stage][mode]
                    if mode == "tear":
                        require(token in index[key]["command"], "wrong replay token")
                        require(
                            index[key]["cli"]["identical"]
                            and not index[key]["unmatched"],
                            "diverged replay or unmatched decision",
                        )
                    else:
                        require(
                            [token] == index[key]["request"]["batch"],
                            "wrong replay input",
                        )
                    require(
                        len(runs[key]) == (2 if mode == "tear" else 1)
                        and all(same(row, expected) for row in runs[key]),
                        f"{key} replay drift",
                    )
            print(base, case(faulty), faulty["observation"]["reason"])
    for stage in ("original", "reduced"):
        name = "wrong-test-" + stage
        require(
            len(runs[name]) == 2
            and index[name]["verdict"] == "pass"
            and all(case(r)["plan"] == BASE for r in runs[name])
            and BASE != case(runs[f"tear-{stage}-mutant-0"][0])["plan"],
            "misaddressed replay evidence differs",
        )
    for work, count in [("baseline", 24), ("extension", 72)]:
        require(
            [case(r) for r in runs["tear-" + work]]
            == [case(r) for r in runs["turmoil-" + work]],
            "different workload",
        )
        for mode in ("tear", "turmoil"):
            key = mode + "-" + work
            rows = runs[key]
            require(
                len(rows) == count and not index[key]["failures"],
                f"{key} missing positive evidence",
            )
            traces = [r["observation"]["trace"] for r in rows]
            print(
                key,
                len(rows),
                "trials,",
                len(index[key]["histories"]),
                "command histories,",
                sum(t["verified"] for t in traces),
                "rows,",
                index[key]["categories"],
            )
            if mode == "tear":
                choices = [len(r["scheduling"]["log"]["decisions"]) for r in rows]
                print(
                    "  scheduler choices total, min, max",
                    sum(choices),
                    min(choices),
                    max(choices),
                )
            for seed in (1, 5, 11, 17):
                require(
                    same(rows[seed], runs[f"{key}-repeat-{seed}"][0]),
                    f"{key} seed drift",
                )
    for mode in ("tear", "turmoil"):

        def times(axis, mode=mode):
            return [index[f"{mode}-{axis}-{n}"]["wall_us"] for n in range(4)]

        timed = [f"{mode}-timed-{n}" for n in range(4)]
        warm = [r["runtime_us"] for k in timed for r in runs[k][1:]]
        print(
            mode,
            "zero-work and single-run median ms",
            median(times("zero")) / 1000,
            median(times("single")) / 1000,
            "warm ms",
            median(warm) / 1000,
            "timed counts",
            [len(runs[k]) for k in timed],
            "total wall ms",
            sum(times("timed")) / 1000,
        )
        require(all(not index[key]["failures"] for key in timed), "timed failure")
        observed = {kind for key in timed for kind in index[key]["histories"]}
        require(observed == {"mc", "cm"}, "timed run missed an ordering")
    print("Archive checks passed.")


if __name__ == "__main__":
    verify(Path(sys.argv[1]) if len(sys.argv) > 1 else ARCHIVE)
