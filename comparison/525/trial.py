"""Run and archive reproducible #525 observations for both candidate schedulers."""

import argparse
import gzip
import json
import os
import subprocess
from collections import Counter
from pathlib import Path
from statistics import median
from time import perf_counter_ns

from build import ROOT

TEAR = "target/tear/target/debug/tear"
TEST = ["--exact", "interleavings::comparison::run_trial", "--ignored", "--nocapture"]
FAULT = "input-lost-during-cleanup"
CHECKER = "start-before-cause"
BASE = {
    "messages": 1,
    "interrupts": 1,
    "delay_ms": 12,
    "defer_repeats": False,
    "succeed": False,
}
ARCHIVE = ROOT / "comparison" / "525" / "evidence"


def require(test, reason):
    if not test:
        raise RuntimeError(reason)


def case(row):
    obs = row["observation"]
    return {"seed": obs["seed"], "plan": obs["plan"]}


def features(row):
    obs = row["observation"]
    plan, trace = obs["plan"], obs["trace"]
    edges = trace["history"]["edges"]
    kinds = [r[2] for r in trace["events"]]
    commands = [
        k[0]
        for k in kinds
        if k in ("message.received", "control.cancellation_requested")
    ][1:]
    if obs["identity"] == CHECKER:
        require(
            trace["verified"] == 10
            and len(kinds) == 11
            and kinds[-1] == "operation.started",
            "calibration did not catch the first invalid prefix",
        )
        return "calibration", []
    require(
        trace["replay_equal"] and trace["verified"] == len(kinds), "replay incomplete"
    )
    require(trace["history"]["elapsed_ms"] >= plan["delay_ms"], "cleanup too short")
    require(len(kinds) == 20 + len(commands), "unexpected number of journal rows")
    require(
        row["scheduling"] is None or row["scheduling"]["log"]["decisions"],
        "Tear never saw a choice",
    )
    flags = ["late_success" if plan["succeed"] else "late_failure"]
    sent = [e for e in edges if e.startswith(("send-", "stop-"))]
    require(len(sent) == plan["messages"] + plan["interrupts"], "missing actor")
    if obs["identity"] is None:
        require(len(commands) == len(sent), "missing durable input")
        require(trace["same_head_updates"] == len(sent), "steering moved the head")
        require(len(trace["history"]["rejected"]) == 0, "rejected input")
    if plan["messages"] > 1:
        flags.append("repeated_message")
    if plan["interrupts"] > 1:
        flags.append("repeated_interrupt")
    if any(e.startswith("send-") for e in edges[edges.index("cleanup-began") + 1 :]):
        flags.append("steered_during_cleanup")
    if any(e.startswith("stop-") for e in edges[edges.index("cleanup-began") + 1 :]):
        flags.append("interrupted_during_cleanup")
    if edges.index("reply-message-0") > edges.index("stop-0") and edges.index(
        "reply-interrupt-0"
    ) > edges.index("send-0"):
        flags.append("both_first_calls_in_flight")
    return "".join(commands), flags


def summary(rows):
    kinds, categories, failures, inputs = Counter(), Counter(), Counter(), set()
    for row in rows:
        history, flags = features(row)
        kinds[history] += 1
        categories.update(flags)
        identity = row["observation"]["identity"]
        if identity:
            failures[identity] += 1
        inputs.add(json.dumps(row["observation"]["plan"], sort_keys=True))
    return {
        "observations": len(rows),
        "distinct_plans": len(inputs),
        "histories": dict(kinds),
        "categories": dict(categories),
        "failures": dict(failures),
        "warm_median_us": median(r["runtime_us"] for r in rows),
        "unmatched": sum(
            len(r["scheduling"]["unmatched"]) for r in rows if r["scheduling"]
        ),
    }


def same(left, right):
    return all(left[k] == right[k] for k in ("observation", "scheduling"))


class Suite:
    def __init__(self, folder):
        self.folder = folder
        self.folder.mkdir(parents=True, exist_ok=False)
        self.index = {}
        self.tokens = {}
        self.sequence = []

    def call(
        self,
        name,
        mode,
        *,
        binary="fixed",
        request=None,
        test="baseline",
        flags=(),
        expected=None,
        control=False,
    ):
        print(name, flush=True)
        path = self.folder / (name + ".jsonl")
        env = dict(os.environ, VERONA_525_OUTPUT=str(path.absolute()))
        command = ["target/525/" + binary, *TEST]
        if mode == "tear":
            command = [
                TEAR,
                "test",
                "--host",
                " ".join(command),
                "--test",
                test,
                "--jobs",
                "1",
                "--json",
                *flags,
            ]
        else:
            req = self.folder / (name + ".request.json")
            req.write_text(json.dumps(request))
            env["VERONA_525_TURMOIL"] = str(req.absolute())
        start = perf_counter_ns()
        run = subprocess.run(
            command, check=False, text=True, capture_output=True, env=env, timeout=180
        )
        wall_us = (perf_counter_ns() - start) // 1000
        (self.folder / (name + ".out")).write_text(run.stdout)
        if run.stderr:
            (self.folder / (name + ".err")).write_text(run.stderr)
        rows = (
            [json.loads(line) for line in path.read_text().splitlines()]
            if path.exists()
            else []
        )
        cli = json.loads(run.stdout) if mode == "tear" and run.stdout else {}
        if control:
            self.index[name] = {
                "control": True,
                "command": command,
                "request": request if mode == "turmoil" else None,
                "wall_us": wall_us,
                "exit": run.returncode,
                "observations": len(rows),
                "verdict": cli.get("verdict"),
                "steps": cli.get("totalSteps"),
                "stale_token": cli.get("staleToken"),
                "identical": cli.get("identical"),
                "plan": case(rows[0]) if rows else None,
                "unmatched_per_replay": [
                    len(r["scheduling"]["unmatched"]) for r in rows
                ],
                "stderr": run.stderr[:240],
            }
            if rows:
                self.sequence.append(name)
            return cli, rows
        require(
            run.returncode == int(mode == "tear" and expected is not None),
            f"{name} exited {run.returncode}, see {self.folder}/{name}.out {run.stderr[:600]}",
        )
        require(rows, f"{name} had no work")
        if mode == "tear":
            require(
                not cli.get("masked") and cli.get("testId") == test,
                f"{name} masked/wrong test",
            )
            if cli["operation"] == "test":
                require(
                    cli["runs"] == len(rows) == cli["totalSteps"],
                    f"{name} incomplete or empty",
                )
            if cli["operation"] == "replay":
                require(
                    cli["totalSteps"] == 1
                    and cli["replays"] == len(rows)
                    and cli["identical"] is not False
                    and not cli["staleToken"],
                    f"{name} replay stale, vacuous or diverged",
                )
            if expected:
                require(
                    cli["failure"]["kind"]["name"] == expected, f"{name} wrong reason"
                )
        data = summary(rows)
        require(
            set(data["failures"]) == ({expected} if expected else set()),
            f"{name} failure mismatch {data['failures']}",
        )
        self.index[name] = dict(
            mode=mode,
            binary=binary,
            wall_us=wall_us,
            exit=run.returncode,
            command=command,
            request=request if mode == "turmoil" else None,
            **data,
        )
        if cli:
            selection = [
                "runs",
                "passed",
                "failedRuns",
                "totalSteps",
                "reproducedFailure",
                "status",
                "verdict",
                "timeBudgetReached",
                "staleToken",
                "identical",
                "shrinkTrials",
                "shrunkSteps",
                "unshrunkSteps",
                "lastReplayToken",
            ]
            self.index[name]["cli"] = {key: cli[key] for key in selection if key in cli}
            if cli.get("failure"):
                self.index[name]["cli"]["failure"] = {
                    key: cli["failure"][key]
                    for key in ("kind", "origin", "replayToken", "seed")
                }
        self.sequence.append(name)
        return cli, rows

    def paired(self):
        for test, count in [("baseline", 24), ("extension", 72)]:
            flags = [
                "--runs",
                "1",
                "--seeds",
                f"0..{count - 1}",
                "--schedule",
                "random",
                "--no-shrink",
            ]
            _, tear = self.call("tear-" + test, "tear", test=test, flags=flags)
            require(
                [case(r)["seed"] for r in tear] == list(range(count)), "missing seed"
            )
            request = {"batch": [case(r) for r in tear]}
            _, turmoil = self.call("turmoil-" + test, "turmoil", request=request)
            require(request["batch"] == [case(r) for r in turmoil], "plans not matched")
            for mode, rows in [("tear", tear), ("turmoil", turmoil)]:
                stats = self.index[mode + "-" + test]
                if test == "baseline":
                    require(
                        set(stats["histories"]) == {"mc", "cm"},
                        "missing command ordering",
                    )
                else:
                    require(
                        all(
                            stats["categories"].get(c)
                            for c in (
                                "repeated_message",
                                "repeated_interrupt",
                                "steered_during_cleanup",
                                "interrupted_during_cleanup",
                                "late_success",
                                "late_failure",
                            )
                        ),
                        "missing category",
                    )
                require(
                    stats["categories"].get("both_first_calls_in_flight"),
                    "serialized actors",
                )
                for seed in (1, 5, 11, 17):
                    _, repeated = self.call(
                        f"{mode}-{test}-repeat-{seed}",
                        mode,
                        test=test,
                        request={"batch": [case(rows[seed])]},
                        flags=[
                            "--runs",
                            "1",
                            "--seed",
                            str(seed),
                            "--schedule",
                            "random",
                        ],
                    )
                    require(
                        len(repeated) == 1 and same(rows[seed], repeated[0]),
                        "seed diverged",
                    )

    def timing(self):
        # Compare the same baseline workload, one host process at a time.
        for n in range(4):
            for mode in ["tear", "turmoil"] if n % 2 == 0 else ["turmoil", "tear"]:
                key = f"{mode}-zero-{n}"
                _, empty = self.call(
                    key,
                    mode,
                    flags=["--time", "0s", "--runs", "1"],
                    request={"batch": []},
                    control=True,
                )
                require(
                    not empty
                    and self.index[key]["exit"] == (2 if mode == "tear" else 0),
                    "unexpected empty calibration",
                )
                flags = ["--seed", "17", "--schedule", "random", "--runs", "1"]
                self.call(
                    f"{mode}-single-{n}",
                    mode,
                    flags=flags,
                    request={"batch": [{"seed": 17, "plan": BASE}]},
                )
                flags = [
                    "--seed",
                    str(525 + n),
                    "--schedule",
                    "random",
                    "--runs",
                    "100000",
                    "--time",
                    "10s",
                ]
                cli, _ = self.call(
                    f"{mode}-timed-{n}",
                    mode,
                    flags=flags,
                    request={
                        "timed": {
                            "seconds": 10,
                            "first": 525 + 1000 * n,
                            "plans": [BASE],
                        }
                    },
                )
                require(
                    not cli or cli["timeBudgetReached"], "Tear budget not exercised"
                )

    def check_mutation(self):
        cases = [{"seed": i, "plan": BASE} for i in range(16)]
        for mode in ("tear", "turmoil"):
            flags = [
                "--seeds",
                "0..15",
                "--runs",
                "1",
                "--schedule",
                "random",
                "--keep-going",
                "--no-shrink",
            ]
            _, rows = self.call(
                mode + "-mutant-baseline",
                mode,
                binary="mutant",
                flags=flags,
                request={"batch": cases},
                expected=FAULT,
            )
            require(len(rows) == len(cases), "mutation seed count mismatch")
            seen = set()
            for row in rows:
                obs = row["observation"]
                edges = obs["trace"]["history"]["edges"]
                failed = obs["identity"] == FAULT
                require(
                    failed == (edges.index("stop-0") < edges.index("send-0")),
                    "wrong mutation ordering",
                )
                seen.add(failed)
            require(seen == {True, False}, "defect did not depend on the schedule")

    def scheduling(self):
        for strategy in ("default", "pct:2"):
            flags = ["--runs", "1", "--seeds", "0..15", "--no-shrink"]
            if strategy != "default":
                flags += ["--schedule", strategy]
            self.call(f"tear-{strategy.replace(':', '-')}", "tear", flags=flags)

    def calibration(self):
        base = {"seed": 17, "plan": BASE}
        cli, tear = self.call(
            "tear-calibration",
            "tear",
            flags=[
                "--seed",
                "17",
                "--runs",
                "1",
                "--no-shrink",
                "--schedule",
                "random",
                "--plant-bug",
            ],
            expected=CHECKER,
        )
        token = cli["failure"]["replayToken"]
        self.tokens["calibration"] = {"tear": token, "turmoil": base}
        _, turmoil = self.call(
            "turmoil-calibration",
            "turmoil",
            request={"reorder": base},
            expected=CHECKER,
        )
        require(
            tear[0]["observation"]["reason"] == turmoil[0]["observation"]["reason"],
            "different checker symptom",
        )
        for mode, original in [("tear", tear[0]), ("turmoil", turmoil[0])]:
            for plant in (True, False):
                flags = [
                    "--replay",
                    token,
                    "--twice",
                    "--plant-bug" if plant else "--fixed",
                ]
                _, rows = self.call(
                    f"{mode}-calibration-{'bad' if plant else 'fixed'}",
                    mode,
                    flags=flags,
                    request={"reorder": base} if plant else {"batch": [base]},
                    expected=CHECKER if plant else None,
                )
                require(
                    not plant or all(same(original, r) for r in rows),
                    "calibration drift",
                )

    def reductions(self):
        cli, batch = self.call(
            "tear-search",
            "tear",
            binary="mutant",
            test="extension",
            flags=[
                "--seed",
                "525",
                "--runs",
                "24",
                "--schedule",
                "random",
                "--no-shrink",
            ],
            expected=FAULT,
        )
        original = cli["failure"]["replayToken"]
        smaller, _ = self.call(
            "tear-reduce",
            "tear",
            binary="mutant",
            test="extension",
            flags=["--shrink", original],
            expected=FAULT,
        )
        reduced = smaller["failure"]["replayToken"]
        _, cases = self.call(
            "turmoil-search-reduce",
            "turmoil",
            binary="mutant",
            request={"shrink": 525},
            expected=FAULT,
        )
        first = next(r for r in cases if r["observation"]["identity"] == FAULT)
        self.tokens["original"] = {"tear": original, "turmoil": case(first)}
        self.tokens["reduced"] = {"tear": reduced, "turmoil": case(cases[-1])}
        (self.folder / "tokens.json").write_text(
            json.dumps(self.tokens, indent=2) + "\n"
        )
        self.replays({"tear": batch[-1], "turmoil": first}, {})
        # Use the same faulty executable for both deliberate misroutes.
        # Never count a pass without checking what actually executed.
        for which, token in [("original", original), ("reduced", reduced)]:
            _, observations = self.call(
                f"wrong-test-{which}",
                "tear",
                binary="mutant",
                control=True,
                flags=["--replay", token, "--twice"],
            )
            require(
                not observations or all(case(r)["plan"] == BASE for r in observations),
                "unexpected wrong-test control",
            )
        empty, observations = self.call(
            "zero-time", "tear", control=True, flags=["--time", "0s", "--runs", "1"]
        )
        require(
            not observations
            and empty.get("verdict") == "unknown"
            and self.index["zero-time"]["exit"] == 2,
            "zero-work control passed",
        )

    def replays(self, originals, reduced):
        for stage in ("original", "reduced"):
            for mode in ("tear", "turmoil"):
                token = self.tokens[stage][mode]
                failing = None
                for binary in ("mutant", "fixed"):
                    one = None
                    for n in range(3):
                        _, rows = self.call(
                            f"{mode}-{stage}-{binary}-{n}",
                            mode,
                            binary=binary,
                            test="extension",
                            flags=["--replay", token, "--twice"],
                            request={"batch": [token]},
                            expected=FAULT if binary == "mutant" else None,
                        )
                        if one is None:
                            one = rows[0]
                        require(
                            all(same(r, one) for r in rows),
                            "cross-process replay drift",
                        )
                        require(
                            not any(
                                r["scheduling"] and r["scheduling"]["unmatched"]
                                for r in rows
                            ),
                            "replay skipped label decisions",
                        )
                    if binary == "mutant":
                        failing = one
                        if stage == "original":
                            require(
                                same(one, originals[mode]),
                                "different symptom from original search",
                            )
                        elif reduced:
                            require(
                                same(one, reduced[mode]), "reduced evidence drifted"
                            )
                    else:
                        require(
                            case(one) == case(failing)
                            and one["scheduling"] == failing["scheduling"]
                            and one["observation"]["trace"]["history"]["edges"]
                            == failing["observation"]["trace"]["history"]["edges"],
                            "fix reached different scheduling boundaries",
                        )

    def save(self):
        index = self.folder / "index.json"
        index.write_text(json.dumps(self.index, indent=2) + "\n")
        with gzip.open(
            self.folder / "observations.jsonl.gz", "wt", encoding="utf8"
        ) as output:
            for name in self.sequence:
                for line in (self.folder / (name + ".jsonl")).read_text().splitlines():
                    row = dict(run=name, **json.loads(line))
                    print(json.dumps(row, separators=(",", ":")), file=output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, help="fresh output directory")
    parser.add_argument(
        "--saved", action="store_true", help="qualify only the retained failure replays"
    )
    args = parser.parse_args()
    os.chdir(ROOT)
    for var in (
        "SUBQUADRATIC_API_TOKEN",
        "SUBQ_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "VERONA_525_TURMOIL",
        "VERONA_525_OUTPUT",
    ):
        os.environ.pop(var, None)
    suite = Suite(args.folder)
    if args.saved:
        suite.tokens = json.loads((ARCHIVE / "tokens.json").read_text())
        with gzip.open(
            ARCHIVE / "observations.jsonl.gz", "rt", encoding="utf8"
        ) as archive:
            rows = [json.loads(line) for line in archive]
        suite.replays(
            {
                mode: next(
                    r
                    for r in rows
                    if r["run"].startswith(mode + "-search")
                    and r["observation"]["identity"] == FAULT
                )
                for mode in ["tear", "turmoil"]
            },
            {
                mode: next(r for r in rows if r["run"] == mode + "-reduced-mutant-0")
                for mode in ["tear", "turmoil"]
            },
        )
    else:
        suite.calibration()
        suite.check_mutation()
        suite.reductions()
        suite.scheduling()
        suite.paired()
        suite.timing()
    suite.save()
    print("All evidence checks passed.")


if __name__ == "__main__":
    main()
