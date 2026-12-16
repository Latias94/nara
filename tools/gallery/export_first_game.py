#!/usr/bin/env python3
"""Export the browser edition of First Game using the qualified WebGPU fixture."""

import argparse
from pathlib import Path
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.gallery.export_web_demos import export as export_demo
from tools.gallery.manifest import DEFAULT_MANIFEST, read_entries


def export(cli: Path, scratch: Path, output: Path) -> None:
    entry = next((entry for entry in read_entries(DEFAULT_MANIFEST) if entry.slug == "first_game"), None)
    if not entry or entry.export_kind != "project":
        raise ValueError("missing First Game project export")
    export_demo(entry, cli, scratch, output)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, required=True)
    parser.add_argument("--scratch-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        export(args.cli.resolve(), args.scratch_dir.resolve(), args.out)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"First Game export failed: {error}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
