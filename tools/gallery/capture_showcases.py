#!/usr/bin/env python3
"""Run the gallery's automated showcases in manifest order into a fresh capture directory."""

import argparse
from pathlib import Path
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import REPO, parse_command
from tools.gallery.manifest import DEFAULT_MANIFEST, automated_entries, read_entries, validate_targets


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--showcase", metavar="SLUG", help="capture one automated showcase")
    args = parser.parse_args()
    try:
        entries = read_entries(args.manifest)
        showcases = automated_entries(entries, args.showcase)
        validate_targets(entries, REPO)
        output = args.out.resolve()
        output.mkdir(parents=True, exist_ok=True)
        if any((output / entry.slug).exists() for entry in showcases):
            raise ValueError(f"capture directory already contains showcase output: {output}")
        for entry in showcases:
            print(f"Verifying {entry.title}", flush=True)
            command = parse_command(entry.run).words
            subprocess.run([*command, "--", "--help"], cwd=REPO, check=True)
            subprocess.run([*command, "--", "--verify", "--output-dir",
                            str(output / entry.slug)], cwd=REPO, check=True)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Capture failed: {error}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
