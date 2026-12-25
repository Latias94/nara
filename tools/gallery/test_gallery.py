import contextlib
from dataclasses import replace
from html.parser import HTMLParser
from io import StringIO
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import zlib

from tools.ci.cargo_commands import REPO
from tools.gallery import capture_showcases, export_first_game, export_web_demos as exporter
from tools.gallery.web_bundle import validate_web_bundle
from tools.gallery.build_gallery import build
from tools.gallery.check_screenshots import (
    GALLERY_BASELINE, PNG_SIGNATURE, Limits, check_captures, compare_paths, load_baseline, read_png,
)
from tools.gallery.manifest import CATEGORIES, DEFAULT_MANIFEST, automated_entries, read_entries, validate_targets


MANIFEST = '''schema_version = 1
[[example]]
slug = "fixture"
title = "A < B & C"
category = "3D & PBR"
description = "A test with # and an escaped quote \\"inside\\"." # trailing comment
run = "cargo run --locked --example fixture --no-default-features --features dev"
features = ["dev"]
primary_capture = "main.png"
secondary_captures = ["detail.png"]
capture_size = [8, 5]
automated = true
web_export = true
'''


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def capture(path, *, width=8, height=5, delta=0, channels=4, uniform=False,
            transparent=False, filters=(0, 1, 2, 3, 4), checkerboard=0, checkerboard_rows=None):
    rows = []
    raw = bytearray()
    prior = bytes(width * channels)
    for y in range(height):
        row = bytearray()
        pattern = checkerboard if checkerboard_rows is None or y < checkerboard_rows else 0
        for x in range(width):
            values = [23 + (x % 8) * 14 + (y % 5) * 2, 56 + (x % 8) * 3, 31 + (y % 5) * 14]
            if uniform:
                values = [4, 4, 4]
            change = delta + pattern * (1 - 2 * ((x + y) % 2))
            row.extend(min(255, sample + change) for sample in values)
            if channels == 4:
                row.append(0 if transparent else 255)
        kind = filters[y % len(filters)]
        raw.append(kind)
        for index, sample in enumerate(row):
            left = row[index - channels] if index >= channels else 0
            up = prior[index]
            corner = prior[index - channels] if index >= channels else 0
            estimate = left + up - corner
            paeth = min((left, up, corner), key=lambda pixel: abs(estimate - pixel))
            predicted = (0, left, up, (left + up) // 2, paeth)[kind] if kind < 5 else 0
            raw.append((sample - predicted) & 255)
        rows.append(bytes(row))
        prior = row
    header = struct.pack(">IIBBBBB", width, height, 8, 6 if channels == 4 else 2, 0, 0, 0)
    encoded = zlib.compress(raw)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(PNG_SIGNATURE + chunk(b"IHDR", header) + chunk(b"IDAT", encoded[:5])
                     + chunk(b"IDAT", encoded[5:]) + chunk(b"IEND", b""))
    return b"".join(rows)


class Links(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids = []
        self.urls = []
        self.text = []
        self.previews = []

    def handle_starttag(self, tag, attributes):
        attrs = dict(attributes)
        if "id" in attrs:
            self.ids.append(attrs["id"])
        self.urls.extend(attrs[key] for key in ("href", "src") if key in attrs)
        if "data-preview" in attrs:
            self.previews.append(attrs["data-preview"])

    def handle_data(self, text):
        self.text.append(text)


class GalleryTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.manifest = self.root / "gallery.toml"
        self.manifest.write_text(MANIFEST, encoding="utf-8")
        self.captures = self.root / "captures"

    def repository(self):
        (self.root / "Cargo.toml").write_text('''[package]
name = "fixture"
version = "0.0.0"
edition = "2021"
[features]
required = []
dev = ["required"]
[[example]]
name = "fixture"
required-features = ["required"]
''', encoding="utf-8")
        for name in ("src/lib.rs", "examples/fixture.rs"):
            path = self.root / name
            path.parent.mkdir(exist_ok=True)
            path.write_text("fn main() {}\n", encoding="utf-8")

    def capture_set(self):
        for name in ("main.png", "detail.png"):
            capture(self.captures / "fixture" / name)

    def web_export(self, *, kind="project"):
        bundle = self.root / "web/fixture"
        pack = f"packs/{'01' * 32}.npak"
        entrypoint = "nara_example_start" if kind == "example" else "nara_segmented_start"
        files = {
            "index.html": b'<script type="module" src="./boot.js"></script>',
            "boot.js": b'import("./game.js");',
            "style.css": b'body {}',
            "game.js": (
                "import './snippets/helpers.js'; import { report_start } from './snippets/inline0.js';\n"
                f"export default async function init() {{}}\nexport async function {entrypoint}() {{}}\n"
            ).encode(),
            "snippets/helpers.js": b"export {};\n",
            "snippets/inline0.js": b"export function report_start() {}\n",
            "game_bg.wasm": b"\0asm\x01\0\0\0\x01\x04\x01\x60\x00\x00",
            "assets.manifest": (struct.pack("<4sI32xII", b"NMAN", 1, 1, 0)
                                + struct.pack("<Q32sII", 7, bytes([1]) * 32, 0, 0)),
            pack: b"fixture",
            "manifest.json": json.dumps({"packs": [{"path": pack}], "assets": ["style.css"]}).encode(),
        }
        for name, data in files.items():
            path = bundle / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        return bundle, pack

    @staticmethod
    def project_export_json(bundle):
        return json.dumps({
            "build": {"features": []},
            "web_wasm": {"optimized": False, "bytes": (bundle / "game_bg.wasm").stat().st_size},
        })

    def test_extended_manifest_and_target_validation(self):
        self.repository()
        self.manifest.write_text(MANIFEST + '''controls = "WASD · Move"
source = "examples/fixture.rs"
web_kind = "example"
web_features = ["dev"]
web_group = "examples-3d-dev"
capture_cmd = "cargo test --locked -- --exact {output_dir}"
''', encoding="utf-8")
        entry, = read_entries(self.manifest)
        self.assertEqual(entry.controls, "WASD · Move")
        self.assertEqual(entry.web_group, "examples-3d-dev")
        validate_targets([entry, replace(entry, source="examples", run=entry.run + " -- --play")], self.root)
        for change, diagnostic in (
            ({"web_features": []}, "missing required features"),
            ({"web_features": ["lost"]}, "unknown Cargo feature"),
            ({"capture_cmd": "cargo test -- --locked"}, "locked Cargo"),
            ({"capture_cmd": "cargo build --locked"}, "locked Cargo"),
            ({"capture_cmd": "cargo test --locked --test missing"}, "unknown Cargo test"),
            ({"capture_cmd": "cargo run --locked {output_dir}"}, "after --"),
            ({"capture_cmd": "", "run": entry.run + " -- --play"}, "no runtime arguments"),
        ):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, diagnostic):
                validate_targets([replace(entry, **change)], self.root)

    def test_manifest_extension_schema(self):
        entry, = read_entries(self.manifest)
        self.assertEqual(entry.web_features, [])
        self.assertEqual(entry.export_kind, "project")
        for fields in (
            {"web_kind": "other"}, {"web_kind": "project", "web_export": False},
            {"web_features": ["dev"]}, {"web_kind": "example", "web_features": ["dev", "dev"]},
            {"web_kind": "example", "web_features": ["dev/feature"]}, {"web_features": "dev"},
            {"web_kind": "example", "web_project": "reference-game"}, {"web_group": "two words"},
            {"controls": "line\nbreak"}, {"source": 1}, {"automated": False, "capture_cmd": "cargo test --locked"},
        ):
            with self.subTest(fields=fields), self.assertRaises(ValueError):
                text = MANIFEST
                for key, value in fields.items():
                    text = text.replace(f"{key} = true\n", "") + f"{key} = {json.dumps(value)}\n"
                self.manifest.write_text(text, encoding="utf-8")
                read_entries(self.manifest)

    def test_source_and_project_paths(self):
        self.repository()
        self.manifest.write_text(MANIFEST + 'web_project = "game"\n', encoding="utf-8")
        entry, = read_entries(self.manifest)
        game = self.root / "game"
        game.mkdir()
        for name in ("nara.toml", "Cargo.toml"):
            with self.assertRaisesRegex(ValueError, name):
                validate_targets([entry], self.root)
            (game / name).touch()
        validate_targets([entry, replace(entry, web_project="fixture:first_game")], self.root)
        for value in ("../game", "game/../game", game.as_posix(), "C:/game", "missing", "fixture:other"):
            for field in ("web_project", "source"):
                with self.subTest(value=value, field=field), self.assertRaisesRegex(ValueError, field):
                    validate_targets([replace(entry, **{field: value})], self.root)

    def test_escaping_symlinks(self):
        self.repository()
        entry, = read_entries(self.manifest)
        bundle, _ = self.web_export()
        with TemporaryDirectory() as outside:
            try:
                (self.root / "escape").symlink_to(outside, target_is_directory=True)
            except OSError as error:
                self.skipTest(f"symlinks unavailable: {error}")
            for field in ("source", "web_project"):
                with self.assertRaisesRegex(ValueError, field):
                    validate_targets([replace(entry, **{field: "escape"})], self.root)
            (bundle / "link").symlink_to(bundle / "style.css")
            for kind in ("project", "example"):
                with self.assertRaisesRegex(ValueError, "symlink"):
                    validate_web_bundle(bundle, kind=kind)

    def test_bundle_kinds_and_recursive_imports(self):
        bundle, pack = self.web_export(kind="project")
        validate_web_bundle(bundle)
        for kind in ("project", "example"):
            if kind == "example":
                bundle, pack = self.web_export(kind="example")
            entrypoint = "nara_example_start" if kind == "example" else "nara_segmented_start"
            for name, content, diagnostic in (
                ("game_bg.wasm", b"not wasm!", "WebAssembly"),
                ("game_bg.wasm", b"\0asm\x01\0\0\0", "WebAssembly"),
                ("game_bg.wasm", b"\0asm\x01\0\0\0\x01\x08\x01", "truncated WebAssembly"),
                ("game_bg.wasm", b"\0asm\x01\0\0\0\x20\x00", "section id"),
                ("game.js", f"export function {entrypoint}() {{}}\n".encode(), "default Wasm initializer"),
                ("game.js", b"export default async function init() {}\n", entrypoint),
                ("boot.js", None, "missing file"),
                ("style.css", b"", "empty file"),
                ("index.html", b'<script src="./boot.js"></script>', "as a module"),
                ("snippets/helpers.js", b"export * from '../../outside.js';", "escapes"),
                ("snippets/helpers.js", b"import('./missing.js');", "missing file"),
                ("snippets/helpers.js", b"import '/outside.js';", "relative module"),
                ("snippets/helpers.js", b"import('https://example.invalid/code.js');", "relative module"),
            ):
                with self.subTest(kind=kind, name=name, content=content):
                    path = bundle / name
                    original = path.read_bytes()
                    if content is None:
                        path.unlink()
                    else:
                        path.write_bytes(content)
                    with self.assertRaisesRegex(ValueError, diagnostic):
                        validate_web_bundle(bundle, kind=kind)
                    path.write_bytes(original)
        for name in (pack, "assets.manifest", "manifest.json"):
            (bundle / name).unlink()
        (bundle / "game.js").write_text(
            "import './snippets/helpers.js';\n"
            "export function nara_example_start() {}\n"
            "export { initSync, __wbg_init as default };\n",
            encoding="utf-8",
        )
        validate_web_bundle(bundle, kind="example")
        with self.assertRaisesRegex(ValueError, "nara_segmented_start"):
            validate_web_bundle(bundle)
        with self.assertRaisesRegex(ValueError, "unknown"):
            validate_web_bundle(bundle, kind="bogus")

    def test_stage_metadata_and_progressive_links(self):
        self.capture_set()
        bundle, pack = self.web_export(kind="example")
        for name in (pack, "assets.manifest", "manifest.json"):
            (bundle / name).unlink()
        entry, = read_entries(self.manifest)
        entry = replace(entry, web_kind="example", controls='A & D <move> "jump"',
                        source='examples/a&b #1.rs', web_group="examples-3d-dev")
        site = self.root / "site"
        build([entry], site, self.captures, bundle.parent, require_web_demos=True)
        html = (site / "index.html").read_text(encoding="utf-8")
        links = Links()
        links.feed(html)
        self.assertTrue({"sidebar", "overview-view", "stage", "stage-title", "prev", "next", "reload",
                         "fullscreen", "standalone", "controls", "source", "preview", "example-fixture"} <= set(links.ids))
        self.assertIn('class="stage-viewport"', html)
        self.assertIn('href="#example-fixture" data-route="fixture"', html)
        self.assertIn('href="demos/fixture/index.html">Run in Gallery', html)
        self.assertIn('A &amp; D &lt;move&gt; &quot;jump&quot;', html)
        self.assertIn('examples/a%26b%20%231.rs', html)
        self.assertEqual(html.count('class="group"'), 1)
        self.assertNotIn('data-filter="2D"', html)
        self.assertIn('data-filter="3D &amp; PBR"', html)
        data, = json.loads((site / "manifest.json").read_text(encoding="utf-8"))["examples"]
        for field in ("controls", "source", "web_kind", "web_group"):
            self.assertEqual(data[field], getattr(entry, field))
        for path in (site / "gallery.css", site / "gallery.js", *exporter.SHELL.iterdir()):
            self.assertNotRegex(path.read_text(encoding="utf-8"), r"https?://")

    @unittest.skipUnless(shutil.which("node"), "Node is unavailable")
    def test_javascript_syntax(self):
        for path in (exporter.SHELL / "boot.js", exporter.SHELL.parent / "gallery.js"):
            subprocess.run(["node", "--check", str(path)], check=True)

    @unittest.skipUnless(shutil.which("node"), "Node is unavailable")
    def test_streaming_download_progress(self):
        full, short = 2097152, 1572864
        for encoding, length, metadata, expected, response_type in [
            ("br", 400, "2097152", [full, full], "basic"), ("gzip", 400, "2097152", [full, full], "basic"),
            ("br", 400, None, [None, None], "basic"), ("br", 400, "invalid", [None, None], "basic"),
            (None, 2097152, None, [full, full], "basic"), (None, None, None, [None, None], "basic"),
            (None, 1572864, None, [short, None], "basic"), ("br", 400, "1572864", [short, None], "basic"),
            (None, 2097152, "1572864", [full, full], "basic"),
            (None, 1572864, "2097152", [full, full], "cors"),
            (None, 1572864, None, [None, None], "cors"),
            ("identity", 2097152, "1572864", [full, full], "cors"),
        ]:
            with self.subTest(encoding=encoding, length=length, metadata=metadata, response_type=response_type):
                args = json.dumps([encoding, length, metadata, response_type])
                result = subprocess.run(["node", str(exporter.SHELL.parent / "progress.mjs"), args],
                                        capture_output=True, encoding="utf-8")
                self.assertEqual(result.returncode, 0, result.stderr)
                reports = json.loads(result.stdout)
                self.assertEqual(len(reports), 2)
                can_use_length = encoding == "identity" or (not encoding and response_type != "cors")
                for mb, (report, total) in enumerate(zip(reports, expected), 1):
                    label = f"Downloading WebAssembly… {mb}.0 MB"
                    self.assertEqual(report["loaded"], mb * 1024 * 1024)
                    self.assertEqual(report["indeterminate"], total is None)
                    if total is None:
                        self.assertEqual(report["total"], 0)
                        self.assertEqual(report["width"], "")
                        if not can_use_length:
                            label += " (uncompressed)"
                    else:
                        percent = mb * 1048576 * 100 // total
                        self.assertEqual(report["total"], total)
                        suffix = "" if can_use_length else ", uncompressed"
                        label += f" / {total / 1048576:.1f} MB ({percent}%{suffix})"
                        self.assertEqual(report["width"], f"{percent}%")
                    self.assertEqual(report["message"], label)

    @unittest.skipUnless(shutil.which("node"), "Node is unavailable")
    def test_streaming_cancel_and_read_error(self):
        for mode in ("cancel", "error"):
            with self.subTest(mode=mode):
                args = json.dumps(["br", 400, "2097152", "basic", mode])
                result = subprocess.run(["node", str(exporter.SHELL.parent / "progress.mjs"), args],
                                        capture_output=True, encoding="utf-8")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout), [])

    @unittest.skipUnless(shutil.which("node"), "Node is unavailable")
    def test_startup_progress_hook_yield_and_elapsed(self):
        args = json.dumps([None, 2097152, None, "basic", "lifecycle"])
        result = subprocess.run(["node", str(exporter.SHELL.parent / "progress.mjs"), args],
                                capture_output=True, encoding="utf-8")
        self.assertEqual(result.returncode, 0, result.stderr)
        site = self.root / "site-elapsed"
        build(read_entries(self.manifest), site)
        html = (site / "index.html").read_text(encoding="utf-8")
        self.assertIn('<span id="loading-elapsed" hidden></span>', html)
        for css in (site / "gallery.css", exporter.SHELL / "style.css"):
            text = css.read_text(encoding="utf-8")
            self.assertIn("prefers-reduced-motion: reduce", text)
            self.assertIn("pulse-opacity 2s ease-in-out infinite", text)
        self.assertIn('id="nara-status-elapsed"', (exporter.SHELL / "index.html").read_text(encoding="utf-8"))

    @unittest.skipUnless(shutil.which("node"), "Node is unavailable")
    def test_gallery_loading_watchdog(self):
        subprocess.run(["node", str(exporter.SHELL.parent / "watchdog.test.mjs")], check=True)

    def test_character_showcase_keeps_debug_hud(self):
        entry = next(e for e in read_entries(DEFAULT_MANIFEST) if e.slug == "character_physics_showcase")
        self.assertIn("debug-hud", entry.web_features)

    def test_project_profiles_and_caller_overrides_are_preserved(self):
        for manifest in ("Cargo.toml", "reference-game/Cargo.toml", "reference-game-3d/Cargo.toml",
                         "tools/webgpu_e2e/fixtures/common/Cargo.toml.in"):
            with self.subTest(manifest=manifest):
                profile = (REPO / manifest).read_text(encoding="utf-8").split("[profile.wasm-release]", 1)[1]
                lines = [line.partition("#")[0].strip() for line in profile.split("\n[", 1)[0].splitlines()]
                self.assertTrue({'inherits = "release"', 'opt-level = "z"', 'lto = "thin"',
                                 'codegen-units = 1', 'strip = "debuginfo"', 'panic = "abort"'} <= set(lines))

        (self.root / "Cargo.lock").write_bytes(b"pinned")
        project_profile = '[profile.wasm-release]\ninherits = "release"\nopt-level = "s"\n'
        manifest = self.root / "Cargo.toml"
        manifest.write_text(project_profile, encoding="utf-8")
        bundle, _ = self.web_export()
        key = "CARGO_PROFILE_WASM_RELEASE_OPT_LEVEL"
        for overrides in ({}, {key: "2"}):
            with self.subTest(overrides=overrides), patch.object(os, "environ", overrides.copy()), \
                    patch.object(subprocess, "run") as run:
                run.return_value.stdout = self.project_export_json(bundle)
                exporter._export_project(Path("nara"), self.root, bundle)
                self.assertNotIn("env", run.call_args.kwargs)
                self.assertEqual(dict(os.environ), overrides)
                self.assertEqual(manifest.read_text(encoding="utf-8"), project_profile)

    def test_capture_commands_and_prepare_preserve_runtime_arguments(self):
        entry, = read_entries(self.manifest)
        output = self.root / "captures with spaces"
        destination = str(output / entry.slug)

        def write_captures(args, **kwargs):
            if args[-2:] == ["--", "--help"] or args[-4:] == ["build", "cook", "game", "--trusted"]:
                return
            for name in entry.captures():
                capture(output / entry.slug / name)

        with patch.object(subprocess, "run", side_effect=write_captures) as run:
            capture_showcases.capture(replace(entry, prepare="cargo run --locked -- build cook game --trusted",
                                              capture_cmd="cargo test --locked -- --dir={output_dir}"), output)
            self.assertEqual(run.call_count, 2)
            self.assertEqual(run.call_args_list[0].args[0][-4:], ["build", "cook", "game", "--trusted"])
            self.assertEqual(run.call_args.args[0], ["cargo", "test", "--locked", "--", "--dir=" + destination])
            self.assertEqual(run.call_args.kwargs["env"]["NARA_GALLERY_OUTPUT_DIR"], destination)
            run.reset_mock()
            shutil.rmtree(output / entry.slug)
            capture_showcases.capture(entry, output)
            self.assertEqual(run.call_args_list[0].args[0][-2:], ["--", "--help"])
            self.assertEqual(run.call_args.args[0][-3:], ["--verify", "--output-dir", destination])
        shutil.rmtree(output / entry.slug)
        with patch.object(subprocess, "run"):
            with self.assertRaisesRegex(ValueError, "did not produce expected PNGs"):
                capture_showcases.capture(replace(entry, capture_cmd="cargo test --locked -- --help"), output)

    def test_demo_selection_and_project_lock(self):
        entry, = read_entries(self.manifest)
        other = replace(entry, slug="other", web_group="projects")
        entries = [entry, other, replace(entry, slug="native", web_export=False)]
        self.assertEqual(exporter.select_demos(entries, group="projects"), [other])
        self.assertEqual(exporter.select_demos(entries, ["other", "fixture", "other"]), [entry, other])
        with self.assertRaises(ValueError):
            exporter.select_demos(entries, ["native"])
        lock = self.root / "Cargo.lock"
        lock.write_bytes(b"pinned")
        with patch.object(subprocess, "run", side_effect=lambda *a, **kw: lock.write_bytes(b"changed")):
            with self.assertRaisesRegex(ValueError, "Cargo.lock"):
                exporter._export_project(Path("nara"), self.root, self.root / "demo")

    def test_standalone_export_and_atomic_failure(self):
        entry, = read_entries(self.manifest)
        entry = replace(entry, web_kind="example", web_features=["dev", "required"])
        output = self.root / "demos/fixture"
        custom_target = self.root / "custom-out"
        artifact = custom_target / "wasm32-unknown-unknown/wasm-release/examples/fixture.wasm"
        artifact.parent.mkdir(parents=True, exist_ok=True)
        bundle, _ = self.web_export(kind="example")
        shutil.copyfile(bundle / "game_bg.wasm", artifact)
        wasm_opt = self.root / "pinned-wasm-opt"
        wasm_opt.write_bytes(b"opt")

        def build_tool(args, **kwargs):
            if args[0] == "cargo":
                payload = json.dumps({
                    "reason": "compiler-artifact",
                    "target": {"name": "fixture", "kind": ["example"]},
                    "executable": str(artifact),
                })
                return subprocess.CompletedProcess(args, 0, stdout=payload + "\n")
            if args[0] == "wasm-bindgen":
                staging = Path(args[args.index("--out-dir") + 1])
                (staging / "game.js").write_text(
                    "export default async function init() {}\nexport function nara_example_start() {}\n",
                    encoding="utf-8",
                )
                shutil.copyfile(bundle / "game_bg.wasm", staging / "game_bg.wasm")
            return subprocess.CompletedProcess(args, 0, stdout="")

        with patch.dict(os.environ, {"NARA_WASM_OPT": str(wasm_opt)}), patch.object(shutil, "which", return_value=None), \
                patch.object(subprocess, "run", side_effect=build_tool) as run:
            exporter.export(entry, None, self.root, output)
            cargo, bindgen, optimizer = [call.args[0] for call in run.call_args_list]
            self.assertEqual(cargo, ["cargo", "+1.100.0", "build", "--locked", "--target", "wasm32-unknown-unknown",
                                     "--profile", "wasm-release", "--example", "fixture", "--no-default-features",
                                     "--features", "dev,required", "--message-format=json-render-diagnostics"])
            self.assertEqual(Path(bindgen[1]), artifact)
            self.assertEqual(optimizer[:7], [
                str(wasm_opt), "--remove-unused-module-elements", "--duplicate-function-elimination",
                "--vacuum", "--strip-debug", "--strip-dwarf", "--strip-producers",
            ])
            self.assertIn(f'data-wasm-bytes="{artifact.stat().st_size}"',
                          (output / "index.html").read_text(encoding="utf-8"))
            self.assertIn('aria-label="A &lt; B &amp; C"', (output / "index.html").read_text(encoding="utf-8"))
            with patch.dict(os.environ, {"NARA_WASM_OPT": ""}):
                exporter.export(entry, None, self.root, output)
                self.assertIn("--remove-name-section", run.call_args.args[0])
                self.assertIn("--remove-producers-section", run.call_args.args[0])
            (bundle / "game_bg.wasm").write_bytes(b"corrupt")
            with self.assertRaisesRegex(ValueError, "WebAssembly"):
                exporter.export(entry, None, self.root, output)
            validate_web_bundle(output, kind="example")
            self.assertEqual(list(output.parent.iterdir()), [output])
        with patch.dict(os.environ, {"NARA_WASM_OPT": str(self.root / "missing-wasm-opt")}):
            with self.assertRaisesRegex(ValueError, "NARA_WASM_OPT"):
                exporter._resolve_wasm_opt()

    def test_first_game_wrapper_and_direct_project_export(self):
        bundle, _ = self.web_export()
        output = self.root / "out/first_game"
        cli = self.root / "nara"

        def fake_cli(args, **kwargs):
            if args[0] == str(cli):
                self.assertEqual(args[1:3], ["build", "export"])
                self.assertEqual(args[4:7], ["--target", "web", "--out"])
                self.assertEqual(args[-2:], ["--trusted", "--json"])
                self.assertIn("Nara First Game", (Path(args[3]) / "nara.toml").read_text(encoding="utf-8"))
                shutil.copytree(bundle, args[7])
                return subprocess.CompletedProcess(args, 0, stdout=self.project_export_json(bundle))

        with patch.object(subprocess, "run", side_effect=fake_cli) as run:
            export_first_game.export(cli, self.root / "scratch", output)
            self.assertEqual(run.call_count, 3)
            tree = ["cargo", "+1.100.0", "tree", "--target", "wasm32-unknown-unknown", "--prefix", "none"]
            self.assertEqual(run.call_args_list[0].args[0], tree)
            self.assertEqual(run.call_args_list[1].args[0], tree + ["--locked"])
            validate_web_bundle(output)
            self.assertFalse(any((self.root / "scratch").iterdir()))

            project = self.root / "reference-game"
            project.mkdir()
            (project / "nara.toml").write_text('name = "Nara First Game"', encoding="utf-8")
            (project / "Cargo.toml").touch()
            (project / "Cargo.lock").write_bytes(b"pinned")
            entry, = read_entries(self.manifest)
            with patch.object(exporter, "REPO", self.root):
                exporter.export(replace(entry, web_project="reference-game"), cli, self.root, output)
                self.assertEqual(Path(run.call_args.args[0][3]), project)
                implicit = replace(entry, run="cargo run --locked --manifest-path reference-game/Cargo.toml --bin game")
                self.assertEqual(exporter.project_directory(implicit, self.root), project)
            validate_web_bundle(output)

    def test_capture_cli_orders_repeated_selection_and_all(self):
        entry, = read_entries(self.manifest)
        entries = [entry, replace(entry, slug="second"), replace(entry, slug="third")]
        for selection, expected in (([], entries), (["--all"], entries),
                                    (["--showcase", "third", "--showcase", "fixture"], entries[::2])):
            with patch.object(sys, "argv", ["capture", "--out", str(self.captures), *selection]), \
                    patch.object(capture_showcases, "read_entries", return_value=entries), \
                    patch.object(capture_showcases, "validate_targets"), \
                    patch.object(capture_showcases, "capture") as run, contextlib.redirect_stdout(StringIO()):
                self.assertEqual(capture_showcases.main(), 0)
                self.assertEqual([call.args[0] for call in run.call_args_list], expected)

    def test_manifest_validates_feature_alias_and_real_example(self):
        self.repository()
        entries = read_entries(self.manifest)
        validate_targets(entries, self.root)
        self.assertEqual(entries[0].title, "A < B & C")
        self.assertIn('with # and an escaped quote "inside"', entries[0].description)

    def test_manifest_rejects_unknown_fields_invalid_categories_and_duplicates(self):
        bad_manifests = (
            (MANIFEST + 'other = false\n', "unknown fields"),
            (MANIFEST.replace('category = "3D & PBR"', 'category = "2d"'), "invalid category"),
            (MANIFEST + MANIFEST[MANIFEST.index("[[example]]"):], "duplicate slug"),
            (MANIFEST + 'title = "second"\n', "duplicate key"),
            (MANIFEST.replace('slug = "fixture"', 'slug = "../fixture"'), "invalid slug"),
            (MANIFEST.replace('"detail.png"', '"main.png"'), "duplicate capture"),
            (MANIFEST.replace("[8, 5]", "[true, 5]"), "positive dimensions"),
            (MANIFEST.replace('primary_capture = "main.png"', ''), "missing fields"),
            (MANIFEST.replace('"detail.png"', '"../detail.png"'), "plain lowercase PNG"),
        )
        for text, diagnostic in bad_manifests:
            with self.subTest(diagnostic=diagnostic):
                self.manifest.write_text(text, encoding="utf-8")
                with self.assertRaisesRegex(ValueError, diagnostic):
                    read_entries(self.manifest)

    def test_manifest_rejects_nonexistent_example_feature_and_required_feature(self):
        self.repository()
        entry, = read_entries(self.manifest)
        cases = (
            (replace(entry, run=entry.run.replace("--example fixture", "--example missing")), "unknown Cargo example"),
            (replace(entry, run=entry.run.replace("--features dev", "--features lost"), features=["lost"]),
             "unknown Cargo feature"),
            (replace(entry, run=entry.run.removesuffix(" --features dev"), features=[]), "missing required features"),
            (replace(entry, features=["required"]), "must match"),
        )
        for bad_entry, diagnostic in cases:
            with self.subTest(diagnostic=diagnostic), self.assertRaisesRegex(ValueError, diagnostic):
                validate_targets([bad_entry], self.root)
        (self.root / "examples/fixture.rs").unlink()
        with self.assertRaisesRegex(ValueError, "Cargo could not inspect|unknown Cargo example"):
            validate_targets([entry], self.root)

    def test_site_is_deterministic_and_has_working_relative_assets(self):
        self.capture_set()
        entries = read_entries(self.manifest)
        bundle, pack = self.web_export()
        for suffix in ("br", "gz"):
            (bundle / f"game_bg.wasm.{suffix}").write_bytes(b"compressed")
        first, second = self.root / "site", self.root / "another-site"
        build(entries, first, self.captures, bundle.parent, require_web_demos=True)
        build(entries, second, self.captures, bundle.parent, require_web_demos=True)
        for name in ("index.html", "gallery.css", "gallery.js", "manifest.json"):
            self.assertEqual((first / name).read_bytes(), (second / name).read_bytes())
        html = (first / "index.html").read_text(encoding="utf-8")
        links = Links()
        links.feed(html)
        self.assertIn("A < B & C", links.text)
        self.assertIn("A &lt; B &amp; C", html)
        self.assertEqual(len(set(links.ids)), len(links.ids))
        for url in links.urls:
            if url.startswith("#"):
                self.assertIn(url[1:], links.ids)
            elif "://" not in url:
                self.assertTrue((first / url).exists(), url)
        data = json.loads((first / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(data["categories"], list(CATEGORIES))
        self.assertRegex(data["commit"], r"^[a-f0-9]{40}$")
        self.assertIn(data["commit"], html)
        entry, = data["examples"]
        self.assertTrue(entry["web_export"])
        self.assertEqual(entry["web_demo"], "demos/fixture/index.html")
        self.assertEqual(entry["wasmBytes"], (bundle / "game_bg.wasm").stat().st_size)
        for suffix in ("br", "gz"):
            self.assertTrue((bundle / f"game_bg.wasm.{suffix}").is_file())
            self.assertFalse((first / "demos/fixture" / f"game_bg.wasm.{suffix}").exists())
        self.assertEqual(len(entry["images"]), 2)
        self.assertTrue(entry["images"][0]["primary"])
        self.assertEqual((first / "demos/fixture" / pack).read_bytes(), b"fixture")

    def test_site_keeps_sidecars_referenced_by_manifest(self):
        bundle, _ = self.web_export()
        entries = read_entries(self.manifest)
        for suffix in ("br", "gz"):
            (bundle / f"game_bg.wasm.{suffix}").write_bytes(b"compressed")
        for field, path, keep, skip in (
            ("assets", {"path": "./game_bg.wasm.br"}, "br", "gz"),
            ("packs", "game_bg.wasm%2Egz?v=1", "gz", "br"),
        ):
            with self.subTest(field=field):
                (bundle / "manifest.json").write_text(json.dumps({field: [path]}), encoding="utf-8")
                build(entries, self.root / "site", web_demos=bundle.parent)
                published = self.root / "site/demos/fixture"
                self.assertEqual((published / f"game_bg.wasm.{keep}").read_bytes(), b"compressed")
                self.assertFalse((published / f"game_bg.wasm.{skip}").exists())
                validate_web_bundle(published)

    def test_site_revalidates_the_copy_before_publication(self):
        bundle, _ = self.web_export()
        output = self.root / "site"
        copy = shutil.copytree

        def incomplete_copy(source, destination, *args, **kwargs):
            result = copy(source, destination, *args, **kwargs)
            if Path(source) == bundle:
                (Path(destination) / "style.css").unlink()
            return result

        with patch.object(shutil, "copytree", side_effect=incomplete_copy):
            with self.assertRaisesRegex(ValueError, "missing file .*style.css"):
                build(read_entries(self.manifest), output, web_demos=bundle.parent)
        self.assertFalse(output.exists())

    def test_site_handles_absent_and_partial_bundles(self):
        output = self.root / "site"
        entries = read_entries(self.manifest)
        build(entries, output)
        data = json.loads((output / "manifest.json").read_text(encoding="utf-8"))
        self.assertIsNone(data["examples"][0]["web_demo"])
        self.assertTrue(data["examples"][0]["web_export"])
        self.assertEqual(data["examples"][0]["images"], [])
        html = (output / "index.html").read_text(encoding="utf-8")
        self.assertNotIn("Launch WebGPU demo", html)
        self.assertIn('data-web-export="true"', html)
        self.assertIn('data-web-demo="false"', html)
        with self.assertRaisesRegex(ValueError, "no launchable WebGPU demos"):
            build(entries, output, require_web_demos=True)
        (self.root / "web/fixture").mkdir(parents=True)
        with self.assertRaisesRegex(ValueError, "incomplete Web export"):
            build(entries, output, web_demos=self.root / "web")

    def test_pages_requires_first_game_if_it_is_listed(self):
        entry, = read_entries(self.manifest)
        bundle, _ = self.web_export()
        with self.assertRaisesRegex(ValueError, "First Game Web export is required"):
            build([entry, replace(entry, slug="first_game")], self.root / "site",
                  web_demos=bundle.parent, require_web_demos=True)

    def test_site_rejects_missing_or_empty_referenced_bundle_files(self):
        bundle, pack = self.web_export()
        output = self.root / "site"
        entries = read_entries(self.manifest)
        build(entries, output, web_demos=bundle.parent)
        published = (output / "manifest.json").read_bytes()
        for name, replacement, diagnostic in (
            ("snippets/inline0.js", None, "missing file .*inline0.js"),
            (pack, None, "missing file .*npak"),
            (pack, b"", "empty file .*npak"),
            (pack, b"short", "pack length does not match"),
            ("game_bg.wasm", None, "missing file .*wasm"),
            ("game_bg.wasm", b"", "empty file .*wasm"),
            ("manifest.json", b'{"assets": ["missing.txt"]}', "missing file .*missing.txt"),
            ("index.html", b'<script src="./boot.js"></script>', "must load boot.js as a module"),
            ("index.html", b'<meta name="nara-boot-module" content="./boot.js">', "must load boot.js as a module"),
        ):
            path = bundle / name
            original = path.read_bytes()
            with self.subTest(name=name, replacement=replacement):
                if replacement is None:
                    path.unlink()
                else:
                    path.write_bytes(replacement)
                with self.assertRaisesRegex(ValueError, diagnostic):
                    build(entries, output, web_demos=bundle.parent)
                self.assertEqual((output / "manifest.json").read_bytes(), published)
                path.write_bytes(original)

    def test_rebuild_replaces_the_site_without_leaving_stale_files(self):
        self.capture_set()
        bundle, _ = self.web_export()
        output = self.root / "site"
        entries = read_entries(self.manifest)
        build(entries, output, self.captures, bundle.parent)
        (output / "stale.txt").write_text("stale", encoding="utf-8")
        build(entries, output)
        self.assertEqual({path.name for path in output.iterdir()},
                         {"index.html", "manifest.json", "gallery.js", "gallery.css"})
        self.assertEqual(list(self.root.glob(".site-*")), [])

    def test_entry_ids_do_not_collide_with_page_controls(self):
        entry, = read_entries(self.manifest)
        slugs = ("preview", "search", "theme", "preview-next")
        for slug in slugs:
            capture(self.captures / slug / entry.primary_capture)
        output = self.root / "site"
        build([replace(entry, slug=slug) for slug in slugs], output, self.captures)
        links = Links()
        links.feed((output / "index.html").read_text(encoding="utf-8"))
        self.assertEqual(len(set(links.ids)), len(links.ids))
        self.assertEqual(set(links.previews), {f"example-{slug}" for slug in slugs})
        self.assertTrue(set(links.previews) <= set(links.ids))

    def test_automated_gallery_matches_the_baseline_and_both_ci_matrices(self):
        all_entries = read_entries(DEFAULT_MANIFEST)
        entries = automated_entries(all_entries)
        baseline = load_baseline(GALLERY_BASELINE)
        self.assertEqual(set(baseline.images), {f"{entry.slug}/{name}" for entry in entries for name in entry.captures()})
        expected = sorted(entry.slug for entry in entries)
        text = (REPO / ".github/workflows/gallery.yml").read_text(encoding="utf-8")
        block = re.search(r"(?ms)^  capture-showcases:\n(.*?)(?=^  [\w-]+:|\Z)", text)
        self.assertIsNotNone(block, "missing capture-showcases in gallery.yml")
        slug_lines = re.findall(r"(?m)^            slugs: ([^\n]+)$", block[1])
        self.assertTrue(slug_lines, "missing capture-showcases.strategy.matrix.include[*].slugs in gallery.yml")
        captured = [name for line in slug_lines for name in line.split()]
        self.assertEqual(len(captured), len(set(captured)), "duplicate showcase in gallery.yml capture matrix")
        self.assertEqual(sorted(captured), expected)

        export_block = re.search(r"(?ms)^  export-web-demos:\n(.*?)(?=^  [\w-]+:|\Z)", text)
        self.assertIsNotNone(export_block, "missing export-web-demos in gallery.yml")
        groups = re.search(r"(?m)^        group: \[([^\]\n]+)\]$", export_block[1])
        self.assertIsNotNone(groups, "missing export-web-demos.strategy.matrix.group in gallery.yml")
        expected_groups = sorted({entry.web_group for entry in all_entries if entry.web_export})
        self.assertTrue(all(expected_groups), "every web_export entry must declare a web_group")
        self.assertEqual(sorted(name.strip() for name in groups[1].split(",")), expected_groups)

    def test_png_decodes_rgb_rgba_split_idat_and_every_filter(self):
        rgb, rgba = self.root / "rgb.png", self.root / "rgba.png"
        capture(rgb, channels=3)
        pixels = capture(rgba)
        self.assertEqual(read_png(rgb).rgba, pixels)
        self.assertEqual(read_png(rgba).rgba, pixels)
        self.assertEqual(read_png(rgb).size, (8, 5))

    def test_png_rejects_corruption_truncation_and_invalid_filters(self):
        path = self.root / "bad.png"
        capture(path)
        data = path.read_bytes()
        for payload, diagnostic in ((data[:-2], "missing IEND"), (data + b"x", "missing IEND"),
                                    (data[:20] + bytes([data[20] ^ 1]) + data[21:], "bad CRC"),
                                    (b"invalid", "signature")):
            with self.subTest(diagnostic=diagnostic), self.assertRaisesRegex(ValueError, diagnostic):
                path.write_bytes(payload)
                read_png(path)
        capture(path, filters=(5,))
        with self.assertRaisesRegex(ValueError, "scanline filter"):
            read_png(path)

    def test_pixel_comparison_accepts_small_drift_and_rejects_large_drift(self):
        first, second = self.root / "a.png", self.root / "b.png"
        capture(first)
        capture(second, delta=3)
        with contextlib.redirect_stdout(StringIO()):
            self.assertTrue(compare_paths(first, second, Limits()))
            capture(second, delta=34)
            self.assertFalse(compare_paths(first, second, Limits()))
        capture(second, width=4)
        with self.assertRaisesRegex(ValueError, "expected 8x5, got 4x5"):
            compare_paths(first, second, Limits())

    def test_capture_sets_check_names_dimensions_and_visible_content(self):
        self.capture_set()
        detail = self.captures / "fixture/detail.png"
        detail.unlink()
        with self.assertRaisesRegex(ValueError, "missing.*detail.png"):
            check_captures(self.manifest, self.captures, Limits())
        capture(detail, width=7)
        with self.assertRaisesRegex(ValueError, "expected 8x5"):
            check_captures(self.manifest, self.captures, Limits())
        for options in ({"uniform": True}, {"transparent": True}):
            capture(detail, **options)
            with self.assertRaisesRegex(ValueError, "blank or nearly uniform"):
                check_captures(self.manifest, self.captures, Limits())
        capture(detail)
        capture(self.captures / "unknown/extra.PNG")
        with self.assertRaisesRegex(ValueError, "unexpected.*extra.PNG"):
            check_captures(self.manifest, self.captures, Limits())

    def test_structured_baselines_and_directory_comparison(self):
        self.capture_set()
        baseline = self.root / "baseline.json"
        with contextlib.redirect_stdout(StringIO()):
            self.assertTrue(check_captures(self.manifest, self.captures, Limits(), write_baseline=baseline))
            self.assertTrue(compare_paths(baseline, self.captures, Limits()))
            self.assertTrue(compare_paths(self.captures, self.captures, Limits()))
            capture(self.captures / "fixture/main.png", delta=27)
            self.assertFalse(check_captures(self.manifest, self.captures, Limits(), baseline=baseline))
        content = json.loads(baseline.read_text(encoding="utf-8"))
        del content["images"]["fixture/detail.png"]
        baseline.write_text(json.dumps(content), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "missing.*detail.png"):
            check_captures(self.manifest, self.captures, Limits(), baseline=baseline)
        content["images"]["fixture/main.png"]["rgb_tiles"] = "broken"
        baseline.write_text(json.dumps(content), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "invalid baseline image metrics"):
            load_baseline(baseline)

    def test_substituting_toon_noon_for_halftone_fails_the_screenshot_command(self):
        self.manifest.write_text(MANIFEST.replace('"fixture"', '"toon_shrine"')
                                 .replace('"main.png"', '"toon_noon.png"')
                                 .replace('"detail.png"', '"toon_halftone.png"').replace("[8, 5]", "[32, 18]"),
                                 encoding="utf-8")
        noon = self.captures / "toon_shrine/toon_noon.png"
        halftone = self.captures / "toon_shrine/toon_halftone.png"
        capture(noon, width=32, height=18)
        capture(halftone, width=32, height=18, checkerboard=2)
        self.assertEqual(read_png(noon).tiles(), read_png(halftone).tiles())
        baseline = self.root / "baseline.json"
        with contextlib.redirect_stdout(StringIO()):
            self.assertTrue(check_captures(self.manifest, self.captures, Limits(), write_baseline=baseline))
        document = json.loads(baseline.read_text(encoding="utf-8"))
        production = json.loads(GALLERY_BASELINE.read_text(encoding="utf-8"))
        expected = {"toon_shrine/toon_noon.png", "toon_shrine/toon_halftone.png"}
        document["distinct_pairs"] = [pair for pair in production["distinct_pairs"] if set(pair["images"]) == expected]
        self.assertEqual(len(document["distinct_pairs"]), 1)
        baseline.write_text(json.dumps(document), encoding="utf-8")
        command = [sys.executable, str(GALLERY_BASELINE.with_name("check_screenshots.py")), "--check-captures",
                   str(self.manifest), str(self.captures), "--baseline", str(baseline), "--showcase", "toon_shrine"]
        self.assertEqual(subprocess.run(command, capture_output=True, check=False).returncode, 0)
        halftone.write_bytes(noon.read_bytes())
        result = subprocess.run(command, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("PASS toon_shrine/toon_halftone.png", result.stdout)
        self.assertIn("FAIL distinct toon_shrine/toon_noon.png vs toon_shrine/toon_halftone.png", result.stdout)
        # Detail confined to the top HUD area must not stand in for the scene effect.
        capture(halftone, width=32, height=18, checkerboard=10, checkerboard_rows=2)
        result = subprocess.run(command, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("PASS toon_shrine/toon_halftone.png", result.stdout)
        self.assertIn("FAIL distinct toon_shrine/toon_noon.png vs toon_shrine/toon_halftone.png", result.stdout)

    def test_a_showcase_job_checks_its_captures_against_the_full_baseline(self):
        second = MANIFEST[MANIFEST.index("[[example]]"):].replace('slug = "fixture"', 'slug = "second"')
        self.manifest.write_text(MANIFEST + second, encoding="utf-8")
        self.capture_set()
        shard = self.root / "showcase-output"
        baseline = self.root / "baseline.json"
        for name in ("main.png", "detail.png"):
            capture(self.captures / "second" / name)
            capture(shard / "fixture" / name)
        with contextlib.redirect_stdout(StringIO()):
            self.assertTrue(check_captures(self.manifest, self.captures, Limits(), write_baseline=baseline))
            self.assertTrue(check_captures(self.manifest, shard, Limits(), baseline=baseline, showcase="fixture"))
        with self.assertRaisesRegex(ValueError, "unknown automated showcase"):
            check_captures(self.manifest, shard, Limits(), baseline=baseline, showcase="missing")
        with self.assertRaisesRegex(ValueError, "baseline must include all"):
            check_captures(self.manifest, shard, Limits(), write_baseline=baseline, showcase="fixture")
        capture(shard / "second/main.png")
        with self.assertRaisesRegex(ValueError, "unexpected.*second/main.png"):
            check_captures(self.manifest, shard, Limits(), baseline=baseline, showcase="fixture")
        content = json.loads(baseline.read_text(encoding="utf-8"))
        del content["images"]["second/detail.png"]
        baseline.write_text(json.dumps(content), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "missing.*second/detail.png"):
            check_captures(self.manifest, shard, Limits(), baseline=baseline, showcase="fixture")


if __name__ == "__main__":
    unittest.main()
