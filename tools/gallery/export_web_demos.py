#!/usr/bin/env python3
"""Build and publish validated Nara projects and standalone Cargo examples by slug."""

from __future__ import annotations

import argparse
import gzip
from html import escape
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.gallery.manifest import DEFAULT_MANIFEST, Entry, project_directory, read_entries, validate_targets
from tools.gallery.wasm_report import report_path, wasm_report, write_report
from tools.gallery.web_bundle import validate_web_bundle
from tools.webgpu_e2e.qualify import CARGO, REPO, generate_project


SHELL = Path(__file__).with_name("example_web")
WASM_OPT_FLAGS = REPO / "crates/nara_cook/src/delivery/web/wasm-opt.txt"
TARGET = "wasm32-unknown-unknown"


def _export_project(cli: Path, project: Path, output: Path) -> dict:
    lockfile = project / "Cargo.lock"
    pinned = lockfile.read_bytes()
    try:
        result = subprocess.run(
            [str(cli), "build", "export", str(project), "--target", "web", "--out", str(output), "--trusted", "--json"],
            cwd=REPO, stdout=subprocess.PIPE, text=True, encoding="utf-8", check=True,
        )
    finally:
        if not lockfile.is_file() or lockfile.read_bytes() != pinned:
            raise ValueError(f"Web export changed {lockfile}")
    delivery = json.loads(result.stdout)
    try:
        features = delivery["build"]["features"]
        optimized = delivery["web_wasm"]["optimized"]
        size = delivery["web_wasm"]["bytes"]
    except (KeyError, TypeError) as error:
        raise ValueError("missing build or web_wasm metadata in nara build export JSON") from error
    if not isinstance(features, list) or not all(isinstance(name, str) for name in features):
        raise ValueError("invalid build.features in nara build export JSON")
    if not isinstance(optimized, bool) or size != (output / "game_bg.wasm").stat().st_size:
        raise ValueError("web_wasm metadata does not match the exported module")
    return {"features": features, "optimized": optimized}


def _first_game(cli: Path, scratch: Path, output: Path) -> dict:
    scratch.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix="gallery-web-", dir=scratch) as directory:
        project = Path(directory) / "first_game"
        generate_project(project, "first_game")
        path = project / "nara.toml"
        manifest = path.read_text(encoding="utf-8")
        path.write_text(manifest.replace('name = "Nara WebGPU Qualification"', 'name = "Nara First Game"', 1),
                        encoding="utf-8")
        # Resolve the standalone fixture once from the workspace's pinned lockfile.
        tree = [*CARGO, "tree", "--target", TARGET, "--prefix", "none"]
        for flags in ([], ["--locked"]):
            subprocess.run(tree + flags, cwd=project, stdout=subprocess.DEVNULL, check=True)
        return _export_project(cli, project, output)


def _resolve_wasm_opt() -> str | None:
    configured = os.environ.get("NARA_WASM_OPT")
    if configured:
        candidate = Path(configured)
        if not candidate.is_file():
            raise ValueError(f"NARA_WASM_OPT does not point to an executable file: {configured}")
        return str(candidate)
    return shutil.which("wasm-opt")


def _build_example_wasm(entry: Entry) -> Path:
    command = [*CARGO, *entry.web_build_args(), "--message-format=json-render-diagnostics"]
    result = subprocess.run(command, cwd=REPO, stdout=subprocess.PIPE, text=True, encoding="utf-8", check=True)
    artifact = None
    for line in result.stdout.splitlines():
        if not line.startswith("{"):
            continue
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact":
            continue
        target = message.get("target") or {}
        if target.get("name") == entry.slug and "example" in target.get("kind", []) and message.get("executable"):
            artifact = Path(message["executable"])
    if artifact is None or not artifact.is_file():
        raise ValueError(f"Cargo did not report a Wasm artifact for example {entry.slug!r}")
    return artifact


def _export_example(entry: Entry, output: Path) -> dict:
    optimizer = _resolve_wasm_opt()
    artifact = _build_example_wasm(entry)
    cargo_bytes = artifact.stat().st_size
    output.mkdir()
    strip = [] if optimizer else ["--remove-name-section", "--remove-producers-section"]
    subprocess.run(["wasm-bindgen", str(artifact), "--target", "web", "--no-typescript",
                    *strip, "--out-dir", str(output), "--out-name", "game"], cwd=REPO, check=True)
    wasm = output / "game_bg.wasm"
    bindgen_bytes = wasm.stat().st_size
    if optimizer:
        flags = WASM_OPT_FLAGS.read_text(encoding="utf-8").split()
        subprocess.run([optimizer, *flags, str(wasm), "-o", str(wasm)], cwd=REPO, check=True)
    html = (SHELL / "index.html").read_text(encoding="utf-8")
    html = html.replace("{wasm_bytes}", str(wasm.stat().st_size))
    (output / "index.html").write_text(html.replace("{game_title}", escape(entry.title)), encoding="utf-8")
    for name in ("style.css", "boot.js"):
        shutil.copyfile(SHELL / name, output / name)
    return {"features": entry.web_features, "cargo_wasm_bytes": cargo_bytes,
            "bindgen_wasm_bytes": bindgen_bytes, "optimized": bool(optimizer)}


def _report_size(slug: str, bundle: Path, report: dict | None) -> None:
    wasm = bundle / "game_bg.wasm"
    br = bundle / "game_bg.wasm.br"
    gz = bundle / "game_bg.wasm.gz"
    sizes = [f"{wasm.stat().st_size} raw"]
    if br.is_file():
        sizes.append(f"{br.stat().st_size} Brotli")
    elif report and report["brotli_bytes"] is not None:
        sizes.append(f"{report['brotli_bytes']} Brotli estimate")
    if gz.is_file():
        sizes.append(f"{gz.stat().st_size} gzip")
    elif report:
        sizes.append(f"{report['gzip_bytes']} gzip-9 estimate")
    else:
        # Estimate transfer size without adding sidecars or a Python Brotli dependency.
        sizes.append(f"{len(gzip.compress(wasm.read_bytes(), compresslevel=6))} gzip-6 estimate")
    print(f"{slug} Wasm bytes: {', '.join(sizes)}", flush=True)


def export(entry: Entry, cli: Path, scratch: Path, output: Path, *, measure: bool = False) -> dict | None:
    """Stage next to the destination so the publish rename stays on one filesystem."""
    output = output.parent.resolve() / output.name
    if not output.name or output.is_symlink() or output.resolve() != output:
        raise ValueError(f"invalid Web demo destination: {output}")
    if output.exists():
        markers = ("index.html", "game_bg.wasm", "game.js")
        if not output.is_dir() or (any(output.iterdir()) and not all((output / name).is_file() for name in markers)):
            raise ValueError(f"refusing to replace a non-demo directory: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=f".{output.name}-", dir=output.parent) as directory:
        staging = Path(directory) / "bundle"
        if entry.export_kind == "example":
            stages = _export_example(entry, staging)
        elif entry.web_project == "fixture:first_game" or (entry.slug == "first_game" and not entry.web_project):
            stages = _first_game(cli, scratch, staging)
        else:
            stages = _export_project(cli, project_directory(entry, REPO), staging)
        bootstrap = set()
        validate_web_bundle(staging, kind=entry.export_kind, bootstrap_files=bootstrap)
        report = None
        if measure:
            report = wasm_report(staging / "game_bg.wasm", slug=entry.slug,
                                 bootstrap_asset_bytes=sum(path.stat().st_size for path in bootstrap), **stages)
        _report_size(entry.slug, staging, report)
        # Keep the backup outside the temporary directory even if rollback itself fails.
        previous = output.parent / f"{Path(directory).name}.previous"
        if previous.exists() or previous.is_symlink():
            raise ValueError(f"invalid backup path: {previous}")
        # A later demo or the final JSON write can fail after this bundle is live.
        # Invalidate both scopes before the first rename, even for opt-out exports.
        report_path(output.parent).unlink(missing_ok=True)
        if entry.web_group:
            report_path(output.parent, entry.web_group).unlink(missing_ok=True)
        if output.exists():
            output.rename(previous)
        try:
            staging.rename(output)
        except OSError:
            if previous.exists():
                previous.rename(output)
            raise
        if previous.exists():
            shutil.rmtree(previous)
        return report


def select_demos(entries: list[Entry], demos: list[str] = None, group: str = None) -> list[Entry]:
    selected = [entry for entry in entries if entry.web_export and (group is None or entry.web_group == group)
                and (not demos or entry.slug in demos)]
    missing = set(demos or []) - {entry.slug for entry in selected}
    if missing:
        raise ValueError(f"unknown or non-exportable demos: {sorted(missing)}")
    if not selected:
        raise ValueError("no Web demos match the selection")
    return selected


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    parser.add_argument("--cli", type=Path, help="Nara executable (required for project exports)")
    parser.add_argument("--scratch-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--no-wasm-report", action="store_true",
                        help="Skip writing the Wasm size report in the output directory")
    selection = parser.add_mutually_exclusive_group(required=True)
    selection.add_argument("--demo", action="append", metavar="SLUG")
    selection.add_argument("--group")
    selection.add_argument("--all", action="store_true")
    args = parser.parse_args()
    try:
        entries = select_demos(read_entries(args.manifest), args.demo, args.group)
        if not args.cli and any(entry.export_kind == "project" for entry in entries):
            parser.error("--cli is required for project exports")
        validate_targets(entries, REPO)
        reports = []
        for entry in entries:
            print(f"Exporting {entry.slug}", flush=True)
            report = export(entry, args.cli.resolve() if args.cli else None, args.scratch_dir.resolve(),
                            args.out / entry.slug, measure=not args.no_wasm_report)
            if report is not None:
                reports.append(report)
        if reports:
            write_report(report_path(args.out, args.group), reports)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Web demo export failed: {error}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
