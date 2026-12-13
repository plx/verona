"""Count recorded proposals in an explicit, private session list (#645)."""

import argparse
import json
import os
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

# Keep all output categories closed. Even a tool name can contain private text.
SAMPLES = ("challenge", "representative")
ACTIONS = ("read", "edit", "shell")
OMITTED = ("sensitive", "invalid")
SKIPS = (*OMITTED, "full", "budget", "truncated")
STATUSES = (
    "answered",
    "unsupported",
    "invalid",
    "rate_limited",
    "overloaded",
    "unavailable",
    "account",
    "timeout",
    "cancelled",
    "uncertain",
    "skipped",
)


def inspect(binary, project, session):
    env = {
        k: os.environ[k]
        for k in (
            "HOME",
            "VERONA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        )
        if k in os.environ
    }
    result = subprocess.run(
        [
            binary,
            "inspect",
            "approval-shadow",
            "--session",
            session,
            "--json",
            "-C",
            project,
        ],
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        check=True,
    )
    return json.loads(result.stdout)


def actions(dataset, session, sample):
    evaluation = dataset["evaluation"]
    if evaluation is None:
        return {}
    corpus = evaluation["corpus"]
    manifest = corpus["manifest"]
    if (
        type(manifest["schema_version"]) is not int
        or manifest["schema_version"] != 1
        or manifest["corpus_version"] != "verona.shadow.v1"
        or not corpus["cases"]
    ):
        raise ValueError("expected native cases")
    result = {}
    for case, entry in zip(corpus["cases"], manifest["entries"], strict=True):
        action = case["input"]["action"]
        op = action["id"]
        if (
            not isinstance(action["tool"], str)
            or case["input"]["session_id"] != session
            or case["provenance"] != {"kind": "private", "source": "verona.shadow.v1"}
            or op != case["id"]
            or op != entry["case_id"]
            or op in result
            or entry["sample"] != sample
            or entry["split"] != "development"
            or case["action_class"] != action["tool"]
        ):
            raise ValueError("inconsistent case")
        result[op] = action["tool"] if action["tool"] in ACTIONS else "other"
    return result


def rows(session, datasets):
    # Reopening can restart the budget ordinal. The operation and preparation
    # are durable identities, including when there is no input to evaluate.
    operations = set()
    events = set()
    if not isinstance(datasets, list):
        raise TypeError("expected a session export")
    for dataset in datasets:
        sample = dataset["settings"]["sample"]
        if sample not in SAMPLES or not dataset["sampling"]:
            raise ValueError("invalid group")
        available = actions(dataset, session, sample)
        for row in dataset["sampling"]:
            prepared = row["prepared"]
            event = prepared["event_id"]
            op = row["operation"]
            skip, status = row["skipped"], row["status"]
            if (
                prepared["session_id"] != session
                or not re.fullmatch("evt_[0-9a-f]{32}", event)
                or event in events
                or not re.fullmatch("opn_[0-9a-f]{32}", op)
                or op in operations
                or type(row["ordinal"]) is not int
                or not 1 <= row["ordinal"] < 2**64
                or status not in STATUSES
                or (status == "skipped" and skip is None)
                or row["submitted"] is not (skip is None)
            ):
                raise ValueError("inconsistent sampling record")
            if skip is not None and (
                skip not in SKIPS or status not in ("skipped", "uncertain")
            ):
                raise ValueError("inconsistent skip")
            if (skip in OMITTED) != (op not in available):
                raise ValueError("missing or unexpected input")
            operations.add(op)
            events.add(event)
            yield sample, available.pop(op, "unavailable"), skip, status
        if available:
            raise ValueError("case without a sampling record")


def empty_counts():
    return {
        "proposals": 0,
        "submitted": 0,
        "answered": 0,
        "skips": Counter(),
        "statuses": Counter(),
    }


def count(groups, sample, action, skip, status):
    bucket = groups.setdefault(sample, {**empty_counts(), "by_action": {}})
    detail = bucket["by_action"].setdefault(action, empty_counts())
    for counts in (bucket, detail):
        counts["proposals"] += 1
        counts["submitted"] += int(skip is None)
        counts["answered"] += int(status == "answered")
        counts["statuses"][status] += 1
        if skip is not None:
            counts["skips"][skip] += 1


def coverage(sessions, read):
    if (
        not sessions
        or len(sessions) != len(set(sessions))
        or any(not re.fullmatch("ses_[0-9a-f]{32}", s) for s in sessions)
    ):
        raise ValueError("expected a nonempty list of distinct session IDs")
    totals = {}
    by_session = []
    for session in sessions:
        groups = {}
        for row in rows(session, read(session)):
            count(groups, *row)
            count(totals, *row)
        by_session.append(groups)
    return {
        "selected": len(sessions),
        "without_samples": by_session.count({}),
        "by_sample": totals,
        "sessions": by_session,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the Verona executable")
    parser.add_argument("--project", required=True, type=Path)
    parser.add_argument(
        "--sessions", required=True, type=Path, help="one session ID per line"
    )
    args = parser.parse_args()
    try:
        binary = args.binary.resolve(strict=True)
        sessions = args.sessions.read_text(encoding="utf-8").splitlines()
        result = coverage(sessions, lambda s: inspect(binary, args.project, s))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        # Neither CLI diagnostics nor exceptions are safe to copy to a report.
        sys.exit(
            "Could not verify the entire selection. Check the binary, project and session list."
        )
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
