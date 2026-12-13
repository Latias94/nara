#!/usr/bin/env python3
"""Validate Cargo selectors in README, AGENTS, and guide code fences."""

import argparse
from pathlib import Path
import re
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import CargoCatalog, REPO, parse_command


FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
CARGO_LINE = re.compile(r"^\s*(?:(?:\$|PS>)\s+)?(cargo(?:\s|$).*)")


def fenced_commands(text: str):
    fence = ""
    powershell = False
    continued = ""
    start = 0
    for number, line in enumerate(text.splitlines(), 1):
        marker = FENCE.match(line)
        if not fence:
            if marker:
                fence, info = marker.groups()
                powershell = info.strip().lower() in ("powershell", "pwsh", "ps1")
            continue
        if marker and marker[1].startswith(fence) and not marker[2].strip():
            fence = ""
            if continued:
                yield start, continued, powershell
                continued = ""
            continue
        if continued:
            command = continued + line.strip()
        else:
            match = CARGO_LINE.match(line)
            if not match:
                continue
            command, start = match[1].rstrip(), number
        if command.endswith("`" if powershell else "\\"):
            continued = command[:-1] + " "
            continue
        yield start, command, powershell
        continued = ""
    if continued:
        yield start, continued, powershell


def check_documents(root: Path) -> tuple[int, list[str]]:
    catalog = CargoCatalog(root)
    files = [root / "README.md", root / "AGENTS.md", *sorted((root / "docs/guides").glob("*.md"))]
    count, errors = 0, []
    for path in files:
        for number, command, powershell in fenced_commands(path.read_text(encoding="utf-8")):
            count += 1
            try:
                parsed = parse_command(command, powershell=powershell)
                if any(parsed.options.values()):
                    catalog.validate(parsed)
            except ValueError as error:
                errors.append(f"{path.relative_to(root).as_posix()}:{number}: {error}")
    return count, errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=REPO)
    args = parser.parse_args()
    try:
        count, errors = check_documents(args.repo)
    except OSError as error:
        parser.exit(1, f"Documentation check failed: {error}\n")
    for error in errors:
        print(error, file=sys.stderr)
    print(f"Checked {count} documented Cargo commands ({len(errors)} errors)")
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
