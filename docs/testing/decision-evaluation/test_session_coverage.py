"""Private selection and denominator checks for the offline rehearsal (#645)."""

import io
import itertools
import json
import os
import subprocess
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import Mock, patch

import session_coverage as audit

SESSION = "ses_" + "1" * 32
SECOND = "ses_" + "2" * 32
PRIVATE = "confidential-fixture"


def dataset(
    index,
    tool="read",
    *,
    skip=None,
    status="answered",
    sample="challenge",
    session=SESSION,
):
    op = f"opn_{index:032x}"
    row = {
        "operation": op,
        "prepared": {"session_id": session, "event_id": f"evt_{index:032x}"},
        "ordinal": 1,  # A fresh observer on each reopen.
        "submitted": skip is None,
        "skipped": skip,
        "status": status,
        "disposition": PRIVATE,
    }
    case = {
        "id": op,
        "action_class": tool,
        "provenance": {"kind": "private", "source": "verona.shadow.v1"},
        "input": {
            "session_id": session,
            "action": {"id": op, "tool": tool, "arguments_json": PRIVATE},
        },
        "outcome": PRIVATE,
        "history": [PRIVATE],
    }
    corpus = {
        "cases": [case],
        "manifest": {
            "schema_version": 1,
            "corpus_version": "verona.shadow.v1",
            "entries": [{"case_id": op, "sample": sample, "split": "development"}],
        },
    }
    return {
        "model": PRIVATE,
        "settings": {"sample": sample, "revision": PRIVATE},
        "sampling": [row],
        "evaluation": None
        if skip in ("invalid", "sensitive")
        else {"corpus": corpus, "report": PRIVATE},
    }


class Coverage(unittest.TestCase):
    def test_sessions_with_no_samples_do_not_inherit_a_sampling_regime(self):
        selected = {
            SESSION: [
                dataset(0),
                dataset(1, PRIVATE, status="uncertain"),
                dataset(2, skip="sensitive", status="skipped"),
                dataset(
                    3, "shell", skip="budget", status="skipped", sample="representative"
                ),
            ],
            SECOND: [],
        }
        summary = audit.coverage([SECOND, SESSION], selected.__getitem__)
        self.assertEqual(summary["selected"], 2)
        self.assertEqual(summary["without_samples"], 1)
        self.assertEqual(summary["sessions"], [{}, summary["by_sample"]])
        challenge = summary["by_sample"]["challenge"]
        self.assertEqual(challenge["proposals"], 3)
        self.assertEqual(challenge["submitted"], 2)
        self.assertEqual(challenge["answered"], 1)
        self.assertEqual(challenge["skips"], {"sensitive": 1})
        self.assertEqual(challenge["by_action"]["other"]["statuses"], {"uncertain": 1})
        self.assertEqual(challenge["by_action"]["unavailable"]["proposals"], 1)
        ordinary = summary["by_sample"]["representative"]
        self.assertEqual(ordinary["by_action"]["shell"]["skips"], {"budget": 1})
        self.assertEqual(ordinary["submitted"], 0)
        for text in (PRIVATE, SESSION, SECOND, "opn_", "evt_"):
            self.assertNotIn(text, json.dumps(summary))

    def test_operation_id_joins_cases_across_omitted_packets_and_ordinal_resets(self):
        group = dataset(1)
        extra = dataset(3, "edit", status="cancelled")
        corpus = group["evaluation"]["corpus"]
        more = extra["evaluation"]["corpus"]
        group["sampling"] += dataset(2, skip="invalid", status="uncertain")["sampling"]
        group["sampling"] += extra["sampling"]
        corpus["cases"] = more["cases"] + corpus["cases"]
        corpus["manifest"]["entries"] = (
            more["manifest"]["entries"] + corpus["manifest"]["entries"]
        )
        result = audit.coverage([SESSION], lambda _: [group])
        counts = result["by_sample"]["challenge"]["by_action"]
        self.assertEqual(counts["edit"]["statuses"], {"cancelled": 1})
        self.assertEqual(counts["unavailable"]["skips"], {"invalid": 1})
        self.assertEqual(counts["read"]["answered"], 1)

    def test_totals_are_conserved_for_each_status_and_skip_combination(self):
        submitted = [status for status in audit.STATUSES if status != "skipped"]
        for status, skip, skipped_status in itertools.product(
            submitted, audit.SKIPS, ("skipped", "uncertain")
        ):

            def read(session, status=status, skip=skip, skipped_status=skipped_status):
                return [
                    dataset(1, "edit", status=status, session=session),
                    dataset(2, skip=skip, status=skipped_status, session=session),
                ]

            report = audit.coverage([SESSION, SECOND], read)
            total = report["by_sample"]["challenge"]
            self.assertEqual(total["submitted"], 2)
            self.assertEqual(total["answered"], 2 * (status == "answered"))
            self.assertEqual(total["skips"], {skip: 2})
            for row in [total, *total["by_action"].values()]:
                self.assertEqual(row["proposals"], sum(row["statuses"].values()))
                self.assertEqual(
                    row["proposals"], row["submitted"] + sum(row["skips"].values())
                )
            for key in ("proposals", "submitted", "answered"):
                self.assertEqual(
                    total[key], sum(r[key] for r in total["by_action"].values())
                )
                self.assertEqual(
                    total[key], sum(r["challenge"][key] for r in report["sessions"])
                )

    def test_ordinals_and_schema_versions_keep_their_native_types(self):
        for ordinal in (False, True, 0, 1.0, -1, 2**64):
            group = dataset(1)
            group["sampling"][0]["ordinal"] = ordinal
            with self.subTest(ordinal=ordinal), self.assertRaises(ValueError):
                audit.coverage([SESSION], Mock(return_value=[group]))
        group = dataset(1)
        group["evaluation"]["corpus"]["manifest"]["schema_version"] = True
        with self.assertRaises(ValueError):
            audit.coverage([SESSION], Mock(return_value=[group]))

    def test_invalid_or_duplicate_enrollment_is_rejected_before_reading(self):
        reader = Mock()
        for ids in ([], [SESSION, SESSION], [SESSION, ""], [SESSION, PRIVATE]):
            with self.assertRaises(ValueError):
                audit.coverage(ids, reader)
        reader.assert_not_called()

    def test_a_bad_group_cannot_silently_shrink_the_denominator(self):
        for bad in [
            [dataset(1), dataset(1)],
            [dataset(1, session=SECOND)],
            [dataset(1, status=PRIVATE)],
            [dataset(1, status="skipped")],
            [dataset(1, sample=PRIVATE)],
            [dataset(1, skip="sensitive")],
            [dataset(1, skip=PRIVATE, status="skipped")],
            [{**dataset(1), "evaluation": None}],
            [{**dataset(1), "sampling": dataset(2)["sampling"]}],
            [
                {
                    **dataset(1),
                    "sampling": dataset(1, skip="sensitive", status="skipped")[
                        "sampling"
                    ],
                }
            ],
            [{**dataset(1), "evaluation": dataset(1, session=SECOND)["evaluation"]}],
            [
                {
                    **dataset(1),
                    "evaluation": dataset(1, sample="representative")["evaluation"],
                }
            ],
        ]:
            with self.assertRaises(ValueError):
                audit.coverage([SESSION], Mock(return_value=bad))

    def test_failed_second_inspection_emits_no_partial_report_or_diagnostics(self):
        args = ["coverage", sys.executable, "--sessions", "list", "--project", PRIVATE]
        first = subprocess.CompletedProcess([], 0, json.dumps([dataset(1)]))
        failure = subprocess.CalledProcessError(1, args, stderr=PRIVATE)
        output = io.StringIO()
        with (
            patch.object(sys, "argv", args),
            patch.object(Path, "read_text", return_value=SESSION + "\n" + SECOND),
            patch.dict(os.environ, {"SUBQUADRATIC_API_TOKEN": PRIVATE}),
            patch.object(subprocess, "run", side_effect=[first, failure]) as run,
            redirect_stdout(output),
            self.assertRaises(SystemExit) as error,
        ):
            audit.main()
        self.assertEqual(output.getvalue(), "")
        self.assertNotIn(PRIVATE, str(error.exception))
        self.assertEqual(run.call_count, 2)
        for call, session in zip(run.call_args_list, [SESSION, SECOND], strict=True):
            self.assertEqual(
                call.args[0][1:6],
                ["inspect", "approval-shadow", "--session", session, "--json"],
            )
            self.assertNotIn("SUBQUADRATIC_API_TOKEN", call.kwargs["env"])


if __name__ == "__main__":
    unittest.main()
