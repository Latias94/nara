import contextlib
from dataclasses import replace
from html.parser import HTMLParser
from io import StringIO
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
import zlib

from tools.ci.cargo_commands import REPO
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

    def web_export(self):
        bundle = self.root / "web/fixture"
        pack = f"packs/{'01' * 32}.npak"
        files = {
            "index.html": b'<script type="module" src="./boot.js"></script>',
            "boot.js": b'import("./game.js");',
            "style.css": b'body {}',
            "game.js": b"import './snippets/helpers.js'; import { report_start } from './snippets/inline0.js';\n",
            "snippets/helpers.js": b"export {};\n",
            "snippets/inline0.js": b"export function report_start() {}\n",
            "game_bg.wasm": b"\0asm\x01\0\0\0\x01\x01\x00",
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
        self.assertEqual(len(entry["images"]), 2)
        self.assertTrue(entry["images"][0]["primary"])
        self.assertEqual((first / "demos/fixture" / pack).read_bytes(), b"fixture")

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
        entries = automated_entries(read_entries(DEFAULT_MANIFEST))
        baseline = load_baseline(GALLERY_BASELINE)
        self.assertEqual(set(baseline.images), {f"{entry.slug}/{name}" for entry in entries for name in entry.captures()})
        expected = sorted(entry.slug for entry in entries)
        for workflow, job in (("ci.yml", "showcases-gpu"), ("gallery.yml", "capture-showcases")):
            with self.subTest(workflow=workflow, job=job):
                text = (REPO / ".github/workflows" / workflow).read_text(encoding="utf-8")
                block = re.search(rf"(?ms)^  {job}:\n(.*?)(?=^  [\w-]+:|\Z)", text)
                self.assertIsNotNone(block, f"missing {job} in {workflow}")
                matrix = re.search(r"(?m)^    strategy:\n(?:^      [^\n]*\n)*?^      matrix:\n"
                                   r"^        showcase: \[([^\]\n]+)\]$", block[1])
                self.assertIsNotNone(matrix, f"missing {job}.strategy.matrix.showcase in {workflow}")
                self.assertEqual(sorted(name.strip() for name in matrix[1].split(",")), expected)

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
