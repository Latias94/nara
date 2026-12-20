import contextlib
from dataclasses import replace
import gzip
from io import StringIO
import json
from pathlib import Path
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

from tools.gallery import export_web_demos as exporter
from tools.gallery import wasm_report
from tools.gallery.manifest import DEFAULT_MANIFEST, read_entries
from tools.gallery.web_bundle import validate_web_bundle


HEADER = b"\0asm\x01\0\0\0"
TYPE = b"\x01\x04\x01\x60\x00\x00"
NAME = b"\x00\x09\x04name\x00\x02\x01x"


class WasmReportTests(unittest.TestCase):
    def test_section_totals_include_framing_and_group_custom_names(self):
        code = b"\x0a\x80\x01" + bytes(128)
        data = b"\x0b\x01\x00"
        other = b"\x00\x04\x03abc"
        module = HEADER + TYPE + NAME + code + other + data + NAME
        sections, custom = wasm_report.parse_sections(module)
        self.assertEqual(sum(sections.values()), len(module) - len(HEADER))
        self.assertEqual(sections["type"], len(TYPE))
        self.assertEqual(sections["code"], len(code))
        self.assertEqual(sections["data"], len(data))
        self.assertEqual(custom, {"name": 2 * len(NAME), "abc": len(other)})
        self.assertEqual(sections["custom"], sum(custom.values()))
        self.assertEqual(sections["memory"], 0)

    def test_all_core_section_ids_and_padded_lengths(self):
        kinds = ("type", "import", "function", "table", "memory", "global",
                 "export", "start", "element", "code", "data", "data_count", "tag")
        for section_id, kind in enumerate(kinds, 1):
            with self.subTest(kind=kind):
                sections, _ = wasm_report.parse_sections(HEADER + bytes([section_id, 0x81, 0, 0]))
                self.assertEqual(sections[kind], 4)

    def test_non_numeric_section_order_with_custom_sections(self):
        tag = b"\x0d\x01\x00"
        global_section = b"\x06\x01\x00"
        data_count = b"\x0c\x01\x00"
        code = b"\x0a\x01\x00"
        module = HEADER + tag + NAME + global_section + data_count + NAME + code
        sections, custom = wasm_report.parse_sections(module)
        for kind in ("tag", "global", "data_count", "code"):
            self.assertEqual(sections[kind], 3)
        self.assertEqual(custom["name"], 2 * len(NAME))
        for invalid in (global_section + tag, code + data_count, code + NAME + code):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                wasm_report.parse_sections(HEADER + invalid)

    def test_rejects_duplicate_and_empty_standard_sections(self):
        for suffix in ("0100", "0d00", "01818080800000"):
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                wasm_report.parse_sections(HEADER + TYPE + bytes.fromhex(suffix))

    def test_rejects_invalid_framing(self):
        for module in (
            b"", b"bad!\x01\0\0\0", b"\0asm\x02\0\0\0", HEADER + b"\xff\x00",
            HEADER + b"\x01\x80", HEADER + b"\x01\x80\x80\x80\x80\x10",
            HEADER + b"\x01\x80\x80\x80\x80\x80\x00", HEADER + TYPE[:-1],
            HEADER + b"\x00\x00" + TYPE, HEADER + b"\x00\x01\x80" + TYPE,
            HEADER + b"\x00\x02\x02x" + TYPE, HEADER + b"\x00\x02\x01\xff",
        ):
            with self.subTest(module=module), self.assertRaises(ValueError):
                wasm_report.parse_sections(module)

    def test_standalone_json_without_brotli(self):
        with TemporaryDirectory() as directory:
            wasm = Path(directory) / "sample.wasm"
            wasm.write_bytes(HEADER + NAME)
            output = StringIO()
            with patch.object(sys, "argv", ["wasm_report.py", str(wasm)]), \
                    patch.dict(sys.modules, {"brotli": None}), \
                    patch("shutil.which", return_value=None), contextlib.redirect_stdout(output):
                wasm_report.main()
            row = json.loads(output.getvalue())
            self.assertEqual(row["slug"], "sample")
            self.assertEqual(row["raw_wasm_bytes"], len(HEADER + NAME))
            self.assertEqual(row["name_section_bytes"], len(NAME))
            self.assertEqual(row["gzip_bytes"], len(gzip.compress(HEADER + NAME, compresslevel=9, mtime=0)))
            for field in ("brotli_bytes", "cargo_wasm_bytes", "bindgen_wasm_bytes", "optimized_wasm_bytes"):
                self.assertIsNone(row[field])

    def test_brotli_cli_fallback(self):
        with patch.dict(sys.modules, {"brotli": None}), patch("shutil.which", return_value="brotli"), \
                patch("subprocess.run", return_value=subprocess.CompletedProcess([], 0, stdout=b"br")) as run:
            self.assertEqual(wasm_report._brotli_size(HEADER), 2)
            self.assertEqual(run.call_args.kwargs["input"], HEADER)

    def test_broken_python_brotli_uses_cli(self):
        backend = Mock()
        backend.compress.side_effect = RuntimeError("backend unavailable")
        with patch.dict(sys.modules, {"brotli": backend}), patch("shutil.which", return_value="brotli"), \
                patch("subprocess.run", return_value=subprocess.CompletedProcess([], 0, stdout=b"br")), \
                contextlib.redirect_stderr(StringIO()) as warnings:
            self.assertEqual(wasm_report._brotli_size(HEADER), 2)
        self.assertIn("backend unavailable", warnings.getvalue())

    def test_broken_brotli_cli_keeps_stdout_json(self):
        with TemporaryDirectory() as directory:
            wasm = Path(directory) / "sample.wasm"
            wasm.write_bytes(HEADER + TYPE)
            for error in (subprocess.CalledProcessError(1, "brotli"), OSError("cannot start brotli")):
                with self.subTest(error=error), patch.object(sys, "argv", ["report", str(wasm)]), \
                        patch.dict(sys.modules, {"brotli": None}), patch("shutil.which", return_value="brotli"), \
                        patch("subprocess.run", side_effect=error), contextlib.redirect_stderr(StringIO()) as warnings, \
                        contextlib.redirect_stdout(StringIO()) as output:
                    wasm_report.main()
                    self.assertIsNone(json.loads(output.getvalue())["brotli_bytes"])
                    self.assertIn("Brotli CLI", warnings.getvalue())

    def test_export_measures_each_stage_and_supports_opt_out(self):
        entry = next(entry for entry in read_entries(DEFAULT_MANIFEST) if entry.slug == "tideport")
        self.assertNotIn("ui-source", entry.web_features)
        with TemporaryDirectory() as directory:
            root = Path(directory)
            artifact = root / "tideport.wasm"
            artifact.write_bytes(HEADER + TYPE + NAME)
            out = root / "demos"
            argv = ["export", "--scratch-dir", directory, "--out", str(out), "--demo", entry.slug]

            def run_tool(args, **kwargs):
                if args[0] == "wasm-bindgen":
                    staging = Path(args[args.index("--out-dir") + 1])
                    (staging / "game_bg.wasm").write_bytes(HEADER + NAME)
                    (staging / "game.js").write_text(
                        "export default function init() {}\nexport function nara_example_start() {}\n",
                        encoding="utf-8",
                    )
                else:
                    self.assertEqual(args[0], "wasm-opt")
                    Path(args[-1]).write_bytes(HEADER + TYPE)

            with patch.object(exporter, "_build_example_wasm", return_value=artifact), \
                    patch.object(exporter, "_resolve_wasm_opt", side_effect=["wasm-opt", None, None]), \
                    patch.object(exporter, "validate_targets"), patch("subprocess.run", side_effect=run_tool), \
                    patch.object(wasm_report, "_brotli_size", return_value=8) as brotli, \
                    patch.object(sys, "argv", argv), contextlib.redirect_stdout(StringIO()):
                self.assertEqual(exporter.main(), 0)
                report = out / "wasm-size-report.json"
                row, = json.loads(report.read_text(encoding="utf-8"))["examples"]
                self.assertEqual(row["slug"], entry.slug)
                self.assertEqual(row["features"], entry.web_features)
                self.assertEqual(row["cargo_wasm_bytes"], artifact.stat().st_size)
                self.assertEqual(row["bindgen_wasm_bytes"], len(HEADER + NAME))
                self.assertEqual(row["optimized_wasm_bytes"], len(HEADER + TYPE))
                self.assertEqual(row["name_section_bytes"], 0)
                self.assertEqual(row["brotli_bytes"], 8)
                shell = ("index.html", "style.css", "boot.js", "game.js")
                self.assertEqual(row["bootstrap_asset_bytes"], sum((out / entry.slug / path).stat().st_size
                                                                  for path in shell))
                self.assertEqual(exporter.main(), 0)
                row, = json.loads(report.read_text(encoding="utf-8"))["examples"]
                self.assertIsNone(row["optimized_wasm_bytes"])
                self.assertEqual(row["raw_wasm_bytes"], row["bindgen_wasm_bytes"])
                self.assertEqual(row["name_section_bytes"], len(NAME))
                argv.append("--no-wasm-report")
                self.assertEqual(exporter.main(), 0)
                self.assertFalse(report.exists())
                self.assertEqual(brotli.call_count, 2)


class ProjectReportTests(unittest.TestCase):
    def test_project_metadata_and_bootstrap_bytes(self):
        entry = next(entry for entry in read_entries(DEFAULT_MANIFEST) if entry.slug == "first_game")
        features = ["full-2d", "web-save"]
        wasm = HEADER + TYPE
        boot = "packs/" + "01" * 32 + ".npak"
        later = "packs/" + "02" * 32 + ".npak"
        files = {
            "game_bg.wasm": wasm,
            "index.html": (b'<script type="module" src="boot.js"></script>'
                           b'<link rel="stylesheet" href="style.css">'),
            "style.css": b"body {}",
            "boot.js": b'import "./game.js";',
            "game.js": b"export default function init() {}\nexport function nara_segmented_start() {}",
            "assets.manifest": (struct.pack("<4sI32xII", b"NMAN", 1, 2, 0)
                                + struct.pack("<Q32sII", 4, bytes([1]) * 32, 0, 0)
                                + struct.pack("<Q32sII", 5, bytes([2]) * 32, 0, 0)),
            boot: b"boot",
            later: b"later",
            "pso_manifest.npso": b"pso",
        }

        def run_cli(args, **kwargs):
            if args[0] == "cargo":
                return subprocess.CompletedProcess(args, 0)
            self.assertIn("--json", args)
            destination = Path(args[args.index("--out") + 1])
            (destination / "packs").mkdir(parents=True)
            for name, contents in files.items():
                (destination / name).write_bytes(contents)
            metadata = {"build": {"features": features},
                        "web_wasm": {"optimized": optimized, "bytes": len(wasm)}}
            return subprocess.CompletedProcess(args, 0, stdout=json.dumps(metadata))

        with TemporaryDirectory() as directory, patch("subprocess.run", side_effect=run_cli), \
                patch.object(wasm_report, "_brotli_size", return_value=None), contextlib.redirect_stdout(StringIO()):
            root = Path(directory)
            project = root / "project"
            project.mkdir()
            (project / "Cargo.lock").write_bytes(b"locked")
            output = root / "demos" / "game"
            for optimized in (True, False):
                with self.subTest(optimized=optimized), patch.object(exporter, "project_directory", return_value=project):
                    selected = entry if optimized else replace(entry, slug="game", web_project="project")
                    row = exporter.export(selected, root / "nara", root, output, measure=True)
                    self.assertEqual(row["features"], features)
                    self.assertEqual(row["optimized_wasm_bytes"], len(wasm) if optimized else None)
                    self.assertIsNone(row["cargo_wasm_bytes"])
                    self.assertIsNone(row["bindgen_wasm_bytes"])
                    expected = set(files) - {later, "game_bg.wasm"}
                    self.assertEqual(row["bootstrap_asset_bytes"], sum(len(files[name]) for name in expected))
                    bootstrap = set()
                    validate_web_bundle(output, bootstrap_files=bootstrap)
                    self.assertEqual(bootstrap, {output.resolve() / name for name in expected})
                    files.pop("pso_manifest.npso", None)
            (output / later).write_bytes(b"bad")
            with self.assertRaisesRegex(ValueError, "pack length"):
                validate_web_bundle(output)


class ReportPublicationTests(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.report = self.root / "wasm-size-report.json"
        entry = next(entry for entry in read_entries(DEFAULT_MANIFEST) if entry.slug == "tideport")
        self.entries = [replace(entry, slug="one", web_group="alpha"),
                        replace(entry, slug="two", web_group="beta")]

    def stage_example(self, entry, staging):
        staging.mkdir()
        (staging / "game_bg.wasm").write_bytes(HEADER + TYPE)
        (staging / "game.js").write_text(
            "export default function init() {}\nexport function nara_example_start() {}\n", encoding="utf-8")
        (staging / "index.html").write_text('<script type="module" src="boot.js"></script>', encoding="utf-8")
        (staging / "boot.js").write_bytes(b"// boot")
        (staging / "style.css").write_bytes(b"body {}")
        return {"features": entry.web_features}

    def run_export(self, *selection):
        argv = ["export", "--scratch-dir", str(self.root), "--out", str(self.root), *selection]
        with patch.object(sys, "argv", argv), patch.object(exporter, "read_entries", return_value=self.entries), \
                patch.object(exporter, "validate_targets"), patch.object(exporter, "_export_example", self.stage_example), \
                patch.object(wasm_report, "_brotli_size", return_value=None), \
                contextlib.redirect_stdout(StringIO()), contextlib.redirect_stderr(StringIO()):
            return exporter.main()

    def test_second_demo_failure_invalidates_old_report(self):
        self.report.write_text("stale", encoding="utf-8")
        (self.root / "two").write_bytes(b"cannot replace")
        with self.assertRaises(SystemExit) as failure:
            self.run_export("--all")
        self.assertEqual(failure.exception.code, 1)
        self.assertTrue((self.root / "one/game_bg.wasm").is_file())
        self.assertFalse(self.report.exists())

    def test_json_replace_failure_invalidates_old_report(self):
        self.report.write_text("stale", encoding="utf-8")
        with patch.object(Path, "replace", side_effect=OSError("replace failed")) as publish, \
                self.assertRaises(SystemExit) as failure:
            self.run_export("--all")
        self.assertEqual(failure.exception.code, 1)
        publish.assert_called_once_with(self.report)
        self.assertEqual(sorted(path.name for path in self.root.iterdir()), ["one", "two"])

    def test_group_reports_merge_once_and_opt_out_invalidates_both_scopes(self):
        for group in ("beta", "alpha"):
            self.assertEqual(self.run_export("--group", group), 0)
        self.assertFalse(self.report.exists())
        alpha = self.root / "wasm-size-report-alpha.json"
        beta = self.root / "wasm-size-report-beta.json"
        self.assertTrue(alpha.is_file() and beta.is_file())
        with patch.object(sys, "argv", ["report", "--merge", str(self.root), "--out", str(self.report)]):
            wasm_report.main()
        rows = json.loads(self.report.read_text(encoding="utf-8"))["examples"]
        self.assertEqual([row["slug"] for row in rows], ["one", "two"])
        self.assertEqual(self.run_export("--group", "alpha", "--no-wasm-report"), 0)
        self.assertFalse(self.report.exists())
        self.assertFalse(alpha.exists())
        self.assertTrue(beta.exists())
        with self.assertRaisesRegex(ValueError, "missing Wasm size reports"):
            wasm_report.merge_reports(self.root, self.report)

    def test_merge_rejects_duplicate_slugs(self):
        for group in ("a", "b"):
            wasm_report.write_report(wasm_report.report_path(self.root, group), [{"slug": "same"}])
        with self.assertRaisesRegex(ValueError, "duplicate slug"):
            wasm_report.merge_reports(self.root, self.report)
        self.assertFalse(self.report.exists())


if __name__ == "__main__":
    unittest.main()
