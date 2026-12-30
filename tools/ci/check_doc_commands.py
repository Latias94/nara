#!/usr/bin/env python3
"""Validate Cargo selectors, features, and Nara CLI commands in repository documentation."""

import argparse
from functools import lru_cache
import json
import math
from pathlib import Path
import re
import shlex
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import CargoCatalog, REPO, parse_command


FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")
COMMAND_LINE = re.compile(
    r"^\s*(?:(\$|PS>)\s+)?"
    r"((?:[A-Za-z_][A-Za-z_0-9]*=(?:[^\s'\"]|'[^']*'|\"[^\"]*\")*\s+)*cargo(?:\s|$).*|nara(?:-shot)?\s+[a-z-].*)"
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


SCHEMA_PATH = REPO / "crates/nara_cli/command-schema.json"


def update_schema(binary: Path) -> None:
    result = subprocess.run([str(binary.resolve()), "help", "--json"], check=True, capture_output=True)
    schema = json.loads(result.stdout)
    if schema.get("name") != "nara" or schema.get("path") != "" or not schema.get("ok"):
        raise ValueError("expected a successful nara help --json response")
    for field in ("ok", "diagnostics", "exit_code", "schema_version", "suppressed_count"):
        schema.pop(field, None)
    SCHEMA_PATH.write_bytes((json.dumps(schema, indent=2, ensure_ascii=False, sort_keys=True) + "\n").encode())
    command_schema.cache_clear()


@lru_cache(maxsize=1)
def command_schema():
    # The Rust parity test compares this export with the same clap tree used by help --json.
    return json.loads(SCHEMA_PATH.read_text(encoding="utf-8"))


def validate_value(arg, value):
    constraint = arg.get("constraint")
    if constraint == "duration":
        total = 0.0
        rest = value
        while rest:
            match = re.match(r"([0-9.]+)(ms|s|m|h)", rest)
            if not match:
                raise ValueError(f"invalid duration {value!r}")
            total += float(match[1]) * {"ms": .001, "s": 1, "m": 60, "h": 3600}[match[2]]
            rest = rest[match.end():]
        if not .001 <= total <= 3600:
            raise ValueError("duration must be between 1ms and 1h")
    if constraint == "positive_f32":
        number = float(value)
        if not math.isfinite(number) or not 0 < number <= 3.4028235e38:
            raise ValueError("expected a positive finite height")


def validate_nara(words: list[str], *, shot=False) -> None:
    root = node = command_schema()
    if shot:
        node = next(child for child in root["subcommands"] if child["name"] == "capture")
    values = {}
    globals_ = [arg for arg in root["arguments"] if arg.get("global")]
    seen = set()
    idx = 0
    position = 1
    help_topic = None
    while idx < len(words):
        word = words[idx]
        idx += 1
        args = node["arguments"] + globals_
        if shot:
            args = [a for a in args if a["id"] not in ("helper", "timeout", "cook") and
                    (not a.get("global") or a["id"] in ("json", "format") or
                     (a["id"] == "project" and node["name"] == "ui"))]
        if word == "--":
            if not any(a.get("last") for a in args):
                raise ValueError(f"unexpected -- after nara {node['path']}")
            break
        if word.startswith("-"):
            flag, equals, value = word.partition("=")
            key = "long" if flag.startswith("--") else "short"
            if key == "short" and len(flag) > 2:
                flag, equals, value = word[:2], "=", word[2:]
            arg = next((a for a in args if a.get(key) == flag.removeprefix("--" if key == "long" else "-")), None)
            if not arg:
                raise ValueError(f"unknown nara option {flag!r}")
            if arg["id"] in ("help", "version"):
                return
            if arg.get("takes_value"):
                if not equals:
                    if idx == len(words) or (words[idx].startswith("-") and (arg["id"] not in ("camera_2d", "camera_3d") or words[idx].startswith("--"))):
                        raise ValueError(f"missing value for {flag}")
                    value = words[idx]
                    idx += 1
            elif equals:
                raise ValueError(f"unexpected value for {flag}")
        elif node["subcommands"] or help_topic is not None:
            parent = help_topic or node
            child = next((c for c in parent["subcommands"] if c["name"] == word), None)
            if not child:
                raise ValueError(f"unknown nara command {word!r} after {parent['path']!r}")
            if help_topic is not None:
                help_topic = child
            elif child["name"] == "help":
                node, help_topic = child, root
            else:
                node = child
            continue
        else:
            value = word
            arg = next((a for a in args if a.get("positional") == position and not a.get("last")), None)
            if not arg:
                raise ValueError(f"unexpected nara argument {word!r}")
            if not arg.get("repeatable"):
                position += 1
        name = arg["id"]
        if arg.get("values") and value not in arg["values"]:
            raise ValueError(f"invalid {name} value {value!r}")
        if name in seen and not arg.get("repeatable"):
            raise ValueError(f"duplicate nara argument {name}")
        validate_value(arg, value)
        values[name] = value
        seen.add(name)
    if node["subcommands"]:
        raise ValueError(f"missing subcommand after nara {node['path']}")
    if node["path"] == "capture scene":
        if shot and "archive" not in seen:
            raise ValueError("nara-shot scene requires --archive")
        limits = seen.intersection(("max_channel_diff", "max_mean_abs_error", "max_outlier_ratio"))
        if "compare" in seen and not limits:
            raise ValueError("--compare requires an explicit comparison limit")
        if "compare" not in seen and (limits or "channel_tolerance" in seen):
            raise ValueError("comparison tolerances require --compare")
    for arg in node["arguments"] + globals_:
        if arg.get("required") and arg["id"] not in seen:
            raise ValueError(f"missing required nara argument {arg['id']}")
        if arg["id"] in seen:
            for key, choices in arg.get("requires_values", {}).items():
                if key in values and values[key] not in choices:
                    raise ValueError(f"invalid {key} for {arg['id']}")
            if seen.intersection(arg.get("conflicts", [])):
                raise ValueError(f"conflicting nara argument {arg['id']}")
            if set(arg.get("requires", [])) - seen:
                raise ValueError(f"missing dependency for {arg['id']}")
    for group in node["required_groups"]:
        members = seen.intersection(group["members"])
        if not members or (not group["multiple"] and len(members) > 1):
            raise ValueError(f"invalid selection for {group['members']}")


def inline_commands(text: str):
    for number, line in enumerate(text.splitlines(), 1):
        for command in re.findall(r"`((?:nara(?:-shot)?|cargo(?: +\+[^ ]+)? +run) [^`]+)`", line):
            # The version handshake documents output, not an invocation. Cargo
            # examples for generated games use manifests outside this workspace.
            if command == "nara-shot <version>":
                continue
            if command.startswith("cargo ") and not re.search(r"\b(?:nara_cli|nara_shot|nara|nara-shot)(?=\s|$)", command):
                continue
            yield number, command, False


def check_documents(root: Path) -> tuple[int, list[str]]:
    catalog = CargoCatalog(root)
    files = [root / "README.md", root / "AGENTS.md", *sorted((root / "docs/guides").glob("*.md"))]
    files.extend(path for name in ("reference-game", "reference-game-3d")
                 if (path := root / name / "README.md").exists())
    files.extend(path for rel in (
        "crates/nara_project/src/workflow/template/README.md",
        "crates/nara_project/src/workflow/template_3d/README.md",
    ) if (path := root / rel).exists())
    files.extend(path for name in ("STRATEGY.md", "llms.txt", "docs/architecture/overview.md",
                                        "examples/ghibli_seasons/BENCHMARK.md", "tools/webgpu_e2e/README.md")
                 if (path := root / name).exists())
    for number in (8, 11, 12):
        files.extend(sorted((root / "docs/architecture/adr").glob(f"ADR-{number:03}-*.md")))
    count, errors = 0, []
    for path in files:
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        for number, command, powershell in (*documented_commands(text), *inline_commands(text)):
            count += 1
            try:
                lexer = shlex.shlex(command, posix=True)
                lexer.whitespace_split = True
                if powershell:
                    lexer.escape = "`"
                words = list(lexer)
                if words and words[0] in ("nara", "nara-shot"):
                    validate_nara(words[1:], shot=words[0] == "nara-shot")
                    continue
                parsed = parse_command(command, powershell=powershell)
                if any(parsed.options.values()) or "--all-features" in parsed.words:
                    previous = lines[number - 2].strip() if number > 1 else ""
                    if previous == f"cd {path.parent.name}" and (path.parent / "Cargo.toml").exists():
                        CargoCatalog(path.parent).validate(parsed)
                    else:
                        catalog.validate(parsed)
                # Cargo selectors exclude the arguments passed through to the binary.
                if parsed.subcommand == "run" and "--" in words:
                    bins = parsed.options["bins"]
                    packages = parsed.options["packages"]
                    for binary, package in (("nara", "nara_cli"), ("nara-shot", "nara_shot")):
                        if binary in bins or (not bins and package in packages and not parsed.options["examples"]):
                            validate_nara(words[words.index("--") + 1:], shot=binary == "nara-shot")
            except ValueError as error:
                errors.append(f"{path.relative_to(root).as_posix()}:{number}: {error}")
    return count, errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=REPO)
    parser.add_argument("--update-schema", type=Path, metavar="BINARY",
                        help="refresh the schema from a default-feature nara binary before checking")
    args = parser.parse_args()
    try:
        if args.update_schema:
            update_schema(args.update_schema)
        count, errors = check_documents(args.repo)
    except (OSError, subprocess.CalledProcessError, ValueError) as error:
        parser.exit(1, f"Documentation check failed: {error}\n")
    for error in errors:
        print(error, file=sys.stderr)
    print(f"Checked {count} documented Cargo and Nara commands ({len(errors)} errors)")
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
