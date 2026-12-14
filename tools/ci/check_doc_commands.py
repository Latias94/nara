#!/usr/bin/env python3
"""Validate Cargo examples, target selectors, and features in repository documentation."""

import argparse
from pathlib import Path
import re
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import CargoCatalog, REPO, parse_command


FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
CARGO_LINE = re.compile(
    r"^\s*(?:(\$|PS>)\s+)?"
    r"((?:[A-Za-z_][A-Za-z_0-9]*=(?:[^\s'\"]|'[^']*'|\"[^\"]*\")*\s+)*cargo(?:\s|$).*)"
)


def documented_commands(text: str):
    fence = ""
    powershell = False
    command_powershell = False
    continued = ""
    start = 0
    for number, line in enumerate(text.splitlines(), 1):
        marker = FENCE.match(line)
        if not fence and marker:
            fence, info = marker.groups()
            powershell = info.strip().lower() in ("powershell", "pwsh", "ps1")
            continue
        if fence and marker and marker[1].startswith(fence) and not marker[2].strip():
            fence = ""
            powershell = False
            if continued:
                yield start, continued, command_powershell
                continued = ""
            continue
        if continued:
            command = continued + line.strip()
        else:
            match = CARGO_LINE.match(line)
            if not match:
                continue
            command, start = match[2].rstrip(), number
            command_powershell = powershell or match[1] == "PS>"
        if command.endswith("`" if command_powershell else "\\"):
            continued = command[:-1] + " "
            continue
        yield start, command, command_powershell
        continued = ""
    if continued:
        yield start, continued, command_powershell


def check_documents(root: Path) -> tuple[int, list[str]]:
    catalog = CargoCatalog(root)
    files = [root / "README.md", root / "AGENTS.md", *sorted((root / "docs/guides").glob("*.md"))]
    count, errors = 0, []
    for path in files:
        for number, command, powershell in documented_commands(path.read_text(encoding="utf-8")):
            count += 1
            try:
                parsed = parse_command(command, powershell=powershell)
                if any(parsed.options.values()) or "--all-features" in parsed.words:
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
