#!/usr/bin/env python3
"""Run the gallery's automated showcases in manifest order into a fresh capture directory."""

import argparse
import os
from pathlib import Path
import shlex
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import REPO, parse_command
from tools.gallery.manifest import DEFAULT_MANIFEST, Entry, automated_entries, read_entries, validate_targets


def _arguments(command: str) -> list[str]:
    # Keep the runtime arguments CargoCatalog deliberately ignores after '--'.
    words = shlex.split(command, comments=True)
    if words[:1] != ["cargo"]:
        raise ValueError("expected a Cargo command")
    return words


def capture(entry: Entry, output: Path) -> None:
    directory = output / entry.slug
    if entry.prepare:
        subprocess.run(_arguments(entry.prepare), cwd=REPO, check=True)
    if entry.capture_cmd:
        args = [word.replace("{output_dir}", str(directory)) for word in _arguments(entry.capture_cmd)]
        subprocess.run(args, cwd=REPO, check=True, env={**os.environ, "NARA_GALLERY_OUTPUT_DIR": str(directory)})
        source_cmd = entry.capture_cmd
    else:
        command = parse_command(entry.run).words
        subprocess.run([*command, "--", "--help"], cwd=REPO, check=True)
        subprocess.run([*command, "--", "--verify", "--output-dir", str(directory)], cwd=REPO, check=True)
        source_cmd = entry.run
    missing = [name for name in entry.captures()
               if not (directory / name).is_file() or (directory / name).stat().st_size == 0]
    if missing:
        raise ValueError(f"{entry.slug}: capture command did not produce expected PNGs {missing} "
                         f"in {directory} ({source_cmd})")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    parser.add_argument("--out", type=Path, required=True)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--showcase", action="append", metavar="SLUG")
    selection.add_argument("--all", action="store_true", help="capture all automated showcases (default)")
    args = parser.parse_args()
    try:
        entries = read_entries(args.manifest)
        showcases = automated_entries(entries)
        if args.showcase:
            missing = set(args.showcase) - {entry.slug for entry in showcases}
            if missing:
                raise ValueError(f"unknown automated showcases: {sorted(missing)}")
            showcases = [entry for entry in showcases if entry.slug in args.showcase]
        validate_targets(entries, REPO)
        output = args.out.resolve()
        output.mkdir(parents=True, exist_ok=True)
        if any((output / entry.slug).exists() for entry in showcases):
            raise ValueError(f"capture directory already contains showcase output: {output}")
        for entry in showcases:
            print(f"Verifying {entry.title}", flush=True)
            capture(entry, output)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Capture failed: {error}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
