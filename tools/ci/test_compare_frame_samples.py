"""Exercise the perf_soak CLI with in-memory reports and candidate history."""

import contextlib
import io
import json
from pathlib import Path
import unittest
from unittest.mock import patch

from tools.ci import compare_frame_samples as compare


class FrameSamples(unittest.TestCase):
    def setUp(self):
        self.files = {}
        self.baselines = []
        self.candidates = []
        self.archive = Path("archive")
        self.add_report(self.baselines, 10)

    def add_report(self, paths, value, host="a", name="ecs steady", **other):
        path = Path(f"batch-{len(self.files):03}.json")
        rows = [{"name": key, "p95_ms": ms} for key, ms in {name: value, **other}.items()]
        doc = {"host_fingerprint": host, "run_id": path.stem, "scenarios": rows}
        self.files[path] = json.dumps(doc).encode()
        paths.append(str(path))
        return path

    def invoke(self, *options):
        output = io.StringIO()
        argv = ["--baseline", *self.baselines, "--candidate", *self.candidates, *options]

        def archive(directory, report):
            self.files[directory / f"{len(self.files):03}.json"] = report.data

        with contextlib.ExitStack() as stack:
            stack.enter_context(contextlib.redirect_stdout(output))
            stack.enter_context(contextlib.redirect_stderr(output))
            stack.enter_context(patch.object(Path, "read_bytes", lambda p: self.files[p]))
            stack.enter_context(patch.object(Path, "is_dir", lambda p: p == self.archive))
            stack.enter_context(patch.object(Path, "mkdir"))
            stack.enter_context(patch.object(Path, "glob", lambda p, _: [
                f for f in reversed(self.files) if f.parent == p
            ]))
            stack.enter_context(patch.object(compare, "archive_report", archive))
            try:
                status = compare.main(argv)
            except SystemExit as error:
                status = error.code
        return status, output.getvalue()

    def test_single_spike_and_exact_threshold_do_not_fail(self):
        for value in (12, 11, 11.001):
            self.add_report(self.candidates, value)
            self.assertEqual(self.invoke()[0], 0)
        self.add_report(self.candidates, 11.001)
        status, log = self.invoke()
        self.assertEqual(status, 1)
        self.assertIn("REGRESSION ecs steady", log)
        self.add_report(self.candidates, 10)
        self.assertEqual(self.invoke()[0], 0)

    def test_last_five_are_selected_per_host_and_scenario_before_median(self):
        # Discard the initial 10. Median of 1, 2, 3, 100, 101 is 3.
        for value in (1, 2, 3, 100, 101):
            self.add_report(self.baselines, value)
            self.add_report(self.baselines, 1000, host="b")
            self.add_report(self.baselines, 1000, name="ecs soak")
        for value in (3.31, 3.31):
            self.add_report(self.candidates, value)
        status, log = self.invoke()
        self.assertEqual(status, 1)
        self.assertIn("median=3 ms (n=5)", log)

    def test_even_median_decimal_threshold_and_configurable_streak(self):
        self.add_report(self.baselines, 20)
        for value in (15.75, 15.76, 15.76):
            self.add_report(self.candidates, value)
        options = ("--threshold-pct", "5", "--consecutive", "3")
        self.assertEqual(self.invoke(*options)[0], 0)
        self.add_report(self.candidates, 15.76)
        self.assertEqual(self.invoke(*options)[0], 1)
        self.assertEqual(self.invoke()[0], 0)

    def test_machine_history_is_independent_and_archived_across_calls(self):
        options = ("--archive-dir", str(self.archive))
        for host, expected in [("a", 0), ("b", 0), ("b", 0), ("a", 1)]:
            self.candidates.clear()
            path = self.add_report(self.candidates, 100, host=host)
            status, log = self.invoke(*options)
            self.assertEqual(status, expected)
            if host == "b":
                self.assertIn("ARCHIVE", log)
            self.assertIn(self.files[path], [
                data for file, data in self.files.items() if file.parent == self.archive
            ])

    def test_retry_of_same_run_never_extends_streak(self):
        self.add_report(self.candidates, 12)
        for _ in range(3):
            self.assertEqual(self.invoke("--archive-dir", str(self.archive))[0], 0)
        self.assertEqual(self.invoke("--consecutive", "1")[0], 1)

    def test_missing_scenario_and_recovery_reset_only_that_streak(self):
        self.add_report(self.baselines, 10, render=10)
        self.add_report(self.candidates, 20, render=12)
        self.add_report(self.candidates, 12, name="render")
        self.add_report(self.candidates, 20, render=12)
        status, log = self.invoke()
        self.assertEqual(status, 1)
        self.assertIn("REGRESSION render", log)
        self.assertIn("OK ecs steady", log)
        self.add_report(self.candidates, 10, render=10)
        self.assertEqual(self.invoke()[0], 0)

    def test_unknown_scenario_or_zero_reference_is_archive_only(self):
        self.add_report(self.baselines, 0, name="render")
        self.add_report(self.candidates, 42, name="new", render=100)
        status, log = self.invoke("--consecutive", "1")
        self.assertEqual(status, 0)
        self.assertEqual(log.count("ARCHIVE"), 2)

    def test_invalid_reports_are_input_errors(self):
        path = self.add_report(self.candidates, 1)
        row = {"name": "ecs", "p95_ms": 1}
        for rows in ([], [row, row], [None], [{}], [{"name": "", "p95_ms": 1}]):
            self.files[path] = json.dumps({"host_fingerprint": "a", "scenarios": rows}).encode()
            self.assertEqual(self.invoke()[0], 2)
        for data in (b"[", b"null", b"{}", b'{"host_fingerprint":" "}'):
            self.files[path] = data
            self.assertEqual(self.invoke()[0], 2)
        for value in (-1, True, None, "12", float("nan"), float("inf")):
            self.candidates.clear()
            self.add_report(self.candidates, value)
            self.assertEqual(self.invoke()[0], 2)

    def test_invalid_options_are_input_errors(self):
        self.add_report(self.candidates, 10)
        for value in ("-1", "NaN", "Infinity", "abc"):
            self.assertEqual(self.invoke("--threshold-pct", value)[0], 2)
        for value in ("0", "-2", "1.5"):
            self.assertEqual(self.invoke("--consecutive", value)[0], 2)


if __name__ == "__main__":
    unittest.main()
