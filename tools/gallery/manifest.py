"""Schema and Cargo validation for examples/gallery.toml."""

from dataclasses import dataclass, field
import json
from pathlib import Path, PureWindowsPath
import re

from tools.ci.cargo_commands import CargoCatalog, REPO, parse_command


DEFAULT_MANIFEST = REPO / "examples/gallery.toml"
CATEGORIES = ("2D", "3D & PBR", "World & Atmosphere", "Character & Physics", "UI & Audio", "WebGPU")
SLUG = re.compile(r"[a-z0-9]+(?:[_-][a-z0-9]+)*")
PNG_NAME = re.compile(r"[a-z0-9]+(?:[_-][a-z0-9]+)*\.png")
ENTRY_FIELDS = {
    "slug": str, "title": str, "category": str, "description": str, "run": str,
    "features": list, "primary_capture": str, "secondary_captures": list,
    "capture_size": list, "automated": bool, "web_export": bool,
}
OPTIONAL_FIELDS = {
    "prepare": str, "controls": str, "source": str, "web_kind": str, "web_features": list,
    "web_project": str, "web_group": str, "capture_cmd": str,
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
    controls: str = ""
    source: str = ""
    web_kind: str = ""
    web_features: list[str] = field(default_factory=list)
    web_project: str = ""
    web_group: str = ""
    capture_cmd: str = ""

    @property
    def export_kind(self) -> str:
        return self.web_kind or ("project" if self.web_export else "")

    def web_build_args(self) -> list[str]:
        args = ["build", "--locked", "--target", "wasm32-unknown-unknown", "--profile", "wasm-release",
                "--example", self.slug, "--no-default-features"]
        if self.web_features:
            args.extend(["--features", ",".join(self.web_features)])
        return args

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
    unknown = row.keys() - ENTRY_FIELDS.keys() - OPTIONAL_FIELDS.keys()
    if missing or unknown:
        raise ValueError(f"missing fields {sorted(missing)}, unknown fields {sorted(unknown)}")
    types = {**ENTRY_FIELDS, **OPTIONAL_FIELDS}
    for name, value in row.items():
        if type(value) is not types[name]:
            raise ValueError(f"invalid {name}")
        if isinstance(value, str) and not value.strip() and (value or name in ENTRY_FIELDS or name == "prepare"):
            raise ValueError(f"invalid {name}")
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
    if entry.web_kind not in ("", "project", "example") or (entry.web_kind and not entry.web_export):
        raise ValueError("invalid web_kind for web_export")
    if entry.web_features and entry.export_kind != "example":
        raise ValueError("web_features require an example Web export")
    if any(not isinstance(name, str) or not SLUG.fullmatch(name) for name in entry.web_features):
        raise ValueError("invalid web_features")
    if len(set(entry.web_features)) != len(entry.web_features):
        raise ValueError("duplicate web_features")
    if entry.web_project and entry.export_kind != "project":
        raise ValueError("web_project requires a project Web export")
    if entry.web_group and not SLUG.fullmatch(entry.web_group):
        raise ValueError("invalid web_group")
    if entry.capture_cmd and not entry.automated:
        raise ValueError("capture_cmd requires an automated entry")
    if "\n" in entry.controls or "\r" in entry.controls:
        raise ValueError("controls must be one line")
    return entry


def _repository_path(root: Path, value: str, label: str) -> Path:
    if PureWindowsPath(value).anchor or ".." in value.split("/") or any(c in value for c in "\\:\0"):
        raise ValueError(f"invalid relative {label} path: {value!r}")
    path = (root / value).resolve()
    if not path.is_relative_to(root) or not (path.is_file() or path.is_dir()):
        raise ValueError(f"{label} must exist inside the repository: {value!r}")
    return path


def project_directory(entry: Entry, root: Path) -> Path:
    """Resolve explicit selectors and the original manifest's reference-game binaries."""
    selector = entry.web_project
    if not selector:
        manifests = parse_command(entry.run).options["manifests"]
        if not manifests:
            raise ValueError("project export requires web_project")
        selector = Path(manifests[0]).parent.as_posix()
    project = _repository_path(root, selector, "web_project")
    for name in ("nara.toml", "Cargo.toml"):
        path = project / name
        if not path.is_file() or not path.resolve().is_relative_to(root):
            raise ValueError(f"web_project must contain {name} inside the repository")
    return project


def validate_targets(entries: list[Entry], root: Path) -> None:
    root = root.resolve()
    catalog = CargoCatalog(root)
    references = {root / name / "Cargo.toml" for name in ("reference-game", "reference-game-3d")}
    for entry in entries:
        try:
            command = parse_command(entry.run)
            if command.subcommand != "run" or "--locked" not in command.words:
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
            if entry.source:
                _repository_path(root, entry.source, "source")
            if entry.export_kind == "example":
                if "example" not in target["kind"]:
                    raise ValueError("example Web exports require a root Cargo example")
                catalog.validate(parse_command("cargo " + " ".join(entry.web_build_args())))
            elif entry.web_project and entry.web_project != "fixture:first_game":
                project_directory(entry, root)
            if entry.capture_cmd:
                capture = parse_command(entry.capture_cmd)
                if capture.subcommand not in ("run", "test") or "--locked" not in capture.words:
                    raise ValueError("capture_cmd must be a locked Cargo run or test command")
                if any("{output_dir}" in word for word in capture.words):
                    raise ValueError("capture_cmd must use {output_dir} after --")
                catalog.validate(capture)
            elif entry.automated and ("example" not in target["kind"] or "--" in entry.run.split()):
                raise ValueError("automated captures need a Cargo example with no runtime arguments")
            if entry.prepare:
                catalog.validate(parse_command(entry.prepare))
        except ValueError as error:
            raise ValueError(f"{entry.slug}: {error}") from error
