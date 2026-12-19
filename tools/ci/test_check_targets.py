"""Exercise the planner without launching Cargo."""

import contextlib
import csv
import io
import json
import unittest
from unittest.mock import patch

from tools.ci import check_targets


METADATA = {"packages": [
    {"name": "other", "targets": [{"name": "foreign", "kind": ["test"]}]},
    {"name": "nara", "targets": [
        {"name": "smoke", "kind": ["test"]},
        {"name": "tideport", "kind": ["example"], "required-features": ["world-3d", "save"]},
        {"name": "nara", "kind": ["lib"]},
        {"name": "tiny", "kind": ["example"], "required-features": []},
    ]},
]}
BASE = ["cargo", "check", "--locked", "-p", "nara", "--no-default-features"]


class CheckTargets(unittest.TestCase):
    def invoke(self, *args):
        output = io.StringIO()
        with patch.object(check_targets.Path, "read_text", return_value=json.dumps(METADATA)), \
             patch.object(check_targets.subprocess, "check_output") as metadata, \
             patch.object(check_targets.subprocess, "run") as run, \
             contextlib.redirect_stdout(output):
            self.assertEqual(check_targets.main(["--metadata-json", "mock.json", *args]), 0)
            metadata.assert_not_called()
            if "--check" not in args:
                run.assert_not_called()
        return output.getvalue(), run

    def test_root_only_exact_features(self):
        rows = check_targets.plan(METADATA)
        self.assertEqual([r["name"] for r in rows], ["tideport", "tiny", "smoke"])
        self.assertEqual(rows[0]["command"], BASE + ["--features", "world-3d,save", "--example", "tideport"])
        self.assertEqual(rows[1]["command"], BASE + ["--example", "tiny"])
        self.assertEqual(rows[2]["command"], BASE + ["--test", "smoke"])

    def test_json_and_repeatable_filters(self):
        output, _ = self.invoke("--json", "--kind", "test", "--kind", "example",
                                "--target-name", "tiny", "--target-name", "smoke")
        self.assertEqual(json.loads(output), check_targets.plan(METADATA, ["tiny", "smoke"]))

    def test_csv(self):
        rows = list(csv.DictReader(io.StringIO(self.invoke("--kind", "example")[0])))
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[0]["required_features"], "world-3d,save")
        self.assertEqual(rows[0]["command"], " ".join(check_targets.plan(METADATA)[0]["command"]))

    def test_unknown_or_excluded_target_is_an_error(self):
        for name in ("foreign", "smoke"):
            with self.subTest(name=name), contextlib.redirect_stderr(io.StringIO()) as err:
                with self.assertRaises(SystemExit) as exit_status:
                    self.invoke("--kind", "example", "--target-name", "tiny", "--target-name", name)
                self.assertEqual(exit_status.exception.code, 2)
                self.assertIn("unknown target", err.getvalue())
                self.assertIn(name, err.getvalue())

    def test_check_runs_only_selected_command_with_mock(self):
        _, run = self.invoke("--check", "--kind", "test")
        run.assert_called_once_with(BASE + ["--test", "smoke"], cwd=check_targets.ROOT,
                                    stdout=check_targets.sys.stderr, check=True)

    def test_abbreviated_check_cannot_start_builds(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as status:
            self.invoke("--ch")
        self.assertEqual(status.exception.code, 2)

    def test_missing_root_is_an_error(self):
        with self.assertRaisesRegex(ValueError, "root package"):
            check_targets.plan({"packages": METADATA["packages"][:1]})


if __name__ == "__main__":
    unittest.main()
