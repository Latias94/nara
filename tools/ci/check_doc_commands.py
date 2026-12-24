#!/usr/bin/env python3
"""Validate Cargo selectors, features, and Nara CLI commands in repository documentation."""

import argparse
from pathlib import Path
import re
import shlex
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import CargoCatalog, REPO, parse_command


FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
COMMAND_LINE = re.compile(
    r"^\s*(?:(\$|PS>)\s+)?"
    r"((?:[A-Za-z_][A-Za-z_0-9]*=(?:[^\s'\"]|'[^']*'|\"[^\"]*\")*\s+)*cargo(?:\s|$).*|nara\s+[a-z-].*)"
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
            match = COMMAND_LINE.match(line)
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


NARA_VERBS = set("new check build run verify session capture find explain inspect asset mcp migrate".split())
NARA_ACTIONS = {
    "verify": "gameplay perf budget replay all",
    "inspect": "project scene asset space schema export-profile",
    "session": "start status pause resume step observe patch sync events rebuild cancel stop",
    "asset": "probe plan apply mv cp sprite-slice sprite-atlas shader-scaffold",
    "mcp": "serve",
    "migrate": "camera spatial",
}


def validate_nara(words: list[str]) -> None:
    args = iter(words[:words.index("--")] if "--" in words else words)
    local = []
    for arg in args:
        if arg in ("--project", "--color", "--message-format"):
            next(args, None)
        elif arg.startswith(("--project=", "--color=", "--message-format=")):
            continue
        elif arg not in ("--trusted", "--json", "--verbose", "--quiet", "-v", "-q", "--deny-warnings"):
            local.append(arg)
    if not local or local[0] in ("help", "--help", "--version", "-h", "-V"):
        return
    verb = local[0]
    if verb not in NARA_VERBS:
        raise ValueError(f"unknown nara command {verb!r}")
    if any(arg in ("-h", "--help") for arg in local):
        return
    if verb in NARA_ACTIONS:
        if len(local) < 2 or local[1] not in NARA_ACTIONS[verb].split():
            raise ValueError(f"expected nara {verb} <{NARA_ACTIONS[verb]}>")
    if verb == "capture" and ("--offline" in local) == any(arg.split("=")[0] == "--session" for arg in local):
        raise ValueError("capture requires --offline or --session")
    if any(arg.split("=")[0] in ("--suite", "--fix-sidecars", "--spatial-query", "--spatial-digest") for arg in local):
        raise ValueError("retired nara option")


def check_documents(root: Path) -> tuple[int, list[str]]:
    catalog = CargoCatalog(root)
    files = [root / "README.md", root / "AGENTS.md", *sorted((root / "docs/guides").glob("*.md"))]
    files.extend(path for name in ("reference-game", "reference-game-3d")
                 if (path := root / name / "README.md").exists())
    files.extend(path for rel in (
        "crates/nara_project/src/workflow/template/README.md",
        "crates/nara_project/src/workflow/template_3d/README.md",
    ) if (path := root / rel).exists())
    count, errors = 0, []
    for path in files:
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        for number, command, powershell in documented_commands(text):
            count += 1
            try:
                if command.split(maxsplit=1)[0] == "nara":
                    validate_nara(shlex.split(command)[1:])
                    continue
                parsed = parse_command(command, powershell=powershell)
                if any(parsed.options.values()) or "--all-features" in parsed.words:
                    previous = lines[number - 2].strip() if number > 1 else ""
                    if previous == f"cd {path.parent.name}" and (path.parent / "Cargo.toml").exists():
                        CargoCatalog(path.parent).validate(parsed)
                    else:
                        catalog.validate(parsed)
                if "nara" in parsed.options["bins"] and "--" in parsed.words:
                    validate_nara(parsed.words[parsed.words.index("--") + 1:])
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
    print(f"Checked {count} documented Cargo and Nara commands ({len(errors)} errors)")
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
