#!/usr/bin/env python3
"""Export the browser edition of First Game using the qualified WebGPU fixture."""

import argparse
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.webgpu_e2e.qualify import CARGO, REPO, generate_project


def export(cli: Path, scratch: Path, output: Path) -> None:
    scratch.mkdir(parents=True, exist_ok=True)
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix="gallery-web-", dir=scratch) as directory:
        project = Path(directory) / "first_game"
        generate_project(project, "first_game")
        project_manifest = project / "nara.toml"
        manifest = project_manifest.read_text(encoding="utf-8")
        manifest = manifest.replace('name = "Nara WebGPU Qualification"', 'name = "Nara First Game"', 1)
        project_manifest.write_text(manifest, encoding="utf-8")
        # Resolve the standalone fixture once from the workspace's pinned lockfile.
        tree = [*CARGO, "tree", "--target", "wasm32-unknown-unknown", "--prefix", "none"]
        for flags in ([], ["--locked"]):
            subprocess.run(tree + flags, cwd=project, stdout=subprocess.DEVNULL, check=True)
        lockfile = project / "Cargo.lock"
        pinned = lockfile.read_bytes()
        subprocess.run([str(cli), "export", str(project), "--target", "web", "--out", str(output),
                        "--trusted"], cwd=REPO, check=True)
        if lockfile.read_bytes() != pinned:
            raise ValueError("Web export changed the fixture's resolved Cargo.lock")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--scratch-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        export(args.cli.resolve(), args.scratch_dir.resolve(), args.out.resolve())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"First Game export failed: {error}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
