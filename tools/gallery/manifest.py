"""Schema and Cargo validation for examples/gallery.toml."""

from dataclasses import dataclass
import json
from pathlib import Path
import re

from tools.ci.cargo_commands import CargoCatalog, REPO, enabled_features, parse_command


DEFAULT_MANIFEST = REPO / "examples/gallery.toml"
CATEGORIES = ("2D", "3D & PBR", "World & Atmosphere", "Character & Physics", "UI & Audio", "WebGPU")
SLUG = re.compile(r"[a-z0-9]+(?:[_-][a-z0-9]+)*")
PNG_NAME = re.compile(r"[a-z0-9]+(?:[_-][a-z0-9]+)*\.png")
ENTRY_FIELDS = {
    "slug": str, "title": str, "category": str, "description": str, "run": str,
    "features": list, "primary_capture": str, "secondary_captures": list,
    "capture_size": list, "automated": bool, "web_export": bool,
}


@dataclass(frozen=True)
class Entry:
    slug: str
    title: str
    category: str
    description: str
    run: str
    features: list[str]
    primary_capture: str
    secondary_captures: list[str]
    capture_size: list[int]
    automated: bool
    web_export: bool
    prepare: str = ""

    def captures(self) -> list[str]:
        return [self.primary_capture, *self.secondary_captures]


def automated_entries(entries: list[Entry], slug: str = None) -> list[Entry]:
    selected = [entry for entry in entries if entry.automated and (slug is None or entry.slug == slug)]
    if selected:
        return selected
    if slug is not None:
        raise ValueError(f"unknown automated showcase {slug!r}")
    raise ValueError("manifest has no automated captures")


def _read_tables(path: Path) -> tuple[dict, list[dict]]:
    # TOML 1.0 subset: one key per line, [[example]] tables, and JSON-compatible
    # strings, integers, booleans and arrays. JSONDecoder handles escapes and quoted #.
    root: dict = {}
    rows: list[dict] = []
    table = root
    decoder = json.JSONDecoder()
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if re.fullmatch(r"\[\[example\]\]\s*(?:#.*)?", line):
            table = {}
            rows.append(table)
            continue
        key, separator, value = line.partition("=")
        key = key.strip()
        try:
            if not separator or not re.fullmatch(r"[a-z_]+", key):
                raise ValueError("expected a key and value or [[example]]")
            if key in table:
                raise ValueError(f"duplicate key {key!r}")
            value = value.lstrip()
            data, end = decoder.raw_decode(value)
            tail = value[end:].lstrip()
            if tail and not tail.startswith("#"):
                raise ValueError(f"unexpected text after {key!r}")
            table[key] = data
        except ValueError as error:
            raise ValueError(f"{path}:{number}: {error}") from error
    return root, rows


def read_entries(path: Path) -> list[Entry]:
    """Validate the capture and site schema without invoking Cargo."""
    root, rows = _read_tables(path)
    if root.keys() != {"schema_version"} or type(root["schema_version"]) is not int or root["schema_version"] != 1:
        raise ValueError(f"{path}: expected schema_version = 1")
    if not rows:
        raise ValueError(f"{path}: expected at least one [[example]]")
    slugs = set()
    entries = []
    for index, row in enumerate(rows, 1):
        try:
            entry = _validate_entry(row)
            if entry.slug in slugs:
                raise ValueError(f"duplicate slug {entry.slug!r}")
        except ValueError as error:
            raise ValueError(f"{path}: example {index}: {error}") from error
        slugs.add(entry.slug)
        entries.append(entry)
    return entries


def _validate_entry(row: dict) -> Entry:
    missing = ENTRY_FIELDS.keys() - row.keys()
    unknown = row.keys() - ENTRY_FIELDS.keys() - {"prepare"}
    if missing or unknown:
        raise ValueError(f"missing fields {sorted(missing)}, unknown fields {sorted(unknown)}")
    for field, kind in {**ENTRY_FIELDS, "prepare": str}.items():
        if field in row and (type(row[field]) is not kind or (kind is str and not row[field].strip())):
            raise ValueError(f"invalid {field}")
    entry = Entry(**row)
    if not SLUG.fullmatch(entry.slug):
        raise ValueError(f"invalid slug {entry.slug!r}")
    if entry.category not in CATEGORIES:
        raise ValueError(f"invalid category {entry.category!r}")
    if any(not isinstance(name, str) or not PNG_NAME.fullmatch(name) for name in entry.captures()):
        raise ValueError("capture filenames must be plain lowercase PNG filenames")
    if len(set(entry.captures())) != len(entry.captures()):
        raise ValueError("duplicate capture filename")
    if len(entry.capture_size) != 2 or any(type(size) is not int or not 0 < size <= 4096 for size in entry.capture_size):
        raise ValueError("capture_size must contain two positive dimensions up to 4096")
    if any(not isinstance(name, str) or not SLUG.fullmatch(name) for name in entry.features):
        raise ValueError("features must be Cargo feature names")
    if len(set(entry.features)) != len(entry.features):
        raise ValueError("duplicate Cargo feature")
    return entry


def validate_targets(entries: list[Entry], root: Path) -> None:
    root = root.resolve()
    catalog = CargoCatalog(root)
    references = {root / name / "Cargo.toml" for name in ("reference-game", "reference-game-3d")}
    for entry in entries:
        try:
            command = parse_command(entry.run)
            if command.words[1:2] != ["run"] or "--locked" not in command.words:
                raise ValueError("run must be a locked Cargo run command")
            if command.features != entry.features:
                raise ValueError("run features must match the features field")
            manifest = catalog.manifest_for(command)
            targets = catalog.validate(command)
            if len(targets) != 1:
                raise ValueError("run must name one Cargo example or reference game binary")
            target = targets[0]
            source = Path(target["src_path"]).resolve()
            if "example" in target["kind"]:
                if (manifest != root / "Cargo.toml" or target["name"] != entry.slug
                        or not source.is_relative_to(root / "examples")):
                    raise ValueError("slug must match a root Cargo example under examples/")
            elif manifest not in references or not source.is_relative_to(manifest.parent):
                raise ValueError("binary must be from a reference game manifest")
            if entry.automated and ("example" not in target["kind"] or "--" in entry.run.split()):
                raise ValueError("automated captures need a Cargo example with no runtime arguments")
            package = next(package for package in catalog.workspace(manifest)["packages"]
                           if target in package["targets"])
            missing = set(target.get("required-features", [])) - enabled_features(package, command)
            if missing:
                raise ValueError(f"missing required features {', '.join(sorted(missing))}")
            if entry.prepare:
                catalog.validate(parse_command(entry.prepare))
        except ValueError as error:
            raise ValueError(f"{entry.slug}: {error}") from error
