"""Inspect Cargo selectors without resolving or downloading dependencies."""

from dataclasses import dataclass
import json
from pathlib import Path
import re
import shlex
import subprocess


REPO = Path(__file__).resolve().parents[2]
VALUE_OPTIONS = {
    "--manifest-path": "manifests", "--path": "paths",
    "--package": "packages", "-p": "packages",
    "--example": "examples", "--bin": "bins",
    "--test": "tests", "--bench": "benches",
    "--features": "features", "-F": "features",
}
ENV_ASSIGNMENT = re.compile(r"[a-zA-Z_][a-zA-Z_0-9]*=")


@dataclass(frozen=True)
class CargoCommand:
    words: list[str]
    options: dict[str, list[str]]

    @property
    def features(self) -> list[str]:
        return [name for group in self.options["features"] for name in re.findall(r"[^,\s]+", group)]

    @property
    def subcommand(self) -> str:
        return next((word for word in self.words[1:] if not word.startswith("+")), "")


def parse_command(command: str, *, powershell: bool = False) -> CargoCommand:
    lexer = shlex.shlex(command, posix=True)
    lexer.whitespace_split = True
    if powershell:
        lexer.escape = "`"
    words = list(lexer)
    first = next((index for index, word in enumerate(words) if not ENV_ASSIGNMENT.match(word)), len(words))
    words = words[first:]
    if words[:1] != ["cargo"]:
        raise ValueError("expected a Cargo command")
    # Everything after Cargo's separator is passed to the example, binary, or test.
    cargo_words = words[:words.index("--")] if "--" in words else words
    options: dict[str, list[str]] = {name: [] for name in VALUE_OPTIONS.values()}
    arguments = iter(cargo_words[1:])
    for argument in arguments:
        flag, separator, value = argument.partition("=")
        if flag not in VALUE_OPTIONS and not argument.startswith("--") and argument[:2] in ("-p", "-F"):
            flag, separator, value = argument[:2], "=", argument[2:]
        if flag not in VALUE_OPTIONS:
            continue
        if not separator:
            value = next(arguments, "")
        if not value.strip() or value.startswith("-"):
            raise ValueError(f"{flag} requires a value")
        options[VALUE_OPTIONS[flag]].append(value)
    return CargoCommand(cargo_words, options)


class CargoCatalog:
    def __init__(self, root: Path):
        self.root = root.resolve()
        self.workspaces: dict[Path, dict] = {}

    def workspace(self, manifest: Path) -> dict:
        if manifest not in self.workspaces:
            result = subprocess.run(
                ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline",
                 "--locked", "--manifest-path", str(manifest)],
                cwd=self.root, capture_output=True, text=True, encoding="utf-8", check=False,
            )
            if result.returncode:
                raise ValueError(f"Cargo could not inspect {manifest.relative_to(self.root)}\n{result.stderr.strip()}")
            self.workspaces[manifest] = json.loads(result.stdout)
        return self.workspaces[manifest]

    def manifest_for(self, command: CargoCommand) -> Path:
        manifests, paths = command.options["manifests"], command.options["paths"]
        if len(manifests) + len(paths) > 1:
            raise ValueError("expected one Cargo manifest or project path")
        if manifests:
            relative = manifests[0]
        elif paths:
            relative = f"{paths[0]}/Cargo.toml"
        else:
            relative = "Cargo.toml"
        manifest = (self.root / relative.replace("\\", "/")).resolve()
        if not manifest.is_relative_to(self.root) or manifest.name != "Cargo.toml" or not manifest.is_file():
            raise ValueError(f"Cargo manifest does not exist in the repository: {relative}")
        return manifest

    def validate(self, command: CargoCommand) -> list[dict]:
        manifest = self.manifest_for(command)
        workspace = self.workspace(manifest)
        packages = {package["name"]: package for package in workspace["packages"]}
        selected = []
        if command.options["packages"]:
            for name in command.options["packages"]:
                if name not in packages:
                    raise ValueError(f"unknown Cargo package {name!r} in {manifest.relative_to(self.root)}")
                selected.append(packages[name])
        elif "--workspace" in command.words:
            selected = list(packages.values())
        else:
            selected = [package for package in packages.values() if Path(package["manifest_path"]) == manifest]
            if not selected:
                default_ids = workspace["workspace_default_members"]
                selected = [package for package in packages.values() if package["id"] in default_ids]

        local = {Path(package["manifest_path"]).parent: package for package in packages.values()}
        for feature in command.features:
            if not any(_has_feature(package, feature, local) for package in selected):
                raise ValueError(f"unknown Cargo feature {feature!r} in {manifest.relative_to(self.root)}")

        targets = []
        for kind, option in (("example", "examples"), ("bin", "bins"), ("test", "tests"), ("bench", "benches")):
            for name in command.options[option]:
                found = [(package, target) for package in selected for target in package["targets"]
                         if target["name"] == name and kind in target["kind"]
                         and Path(target["src_path"]).is_file()]
                if not found:
                    raise ValueError(f"unknown Cargo {kind} {name!r} in {manifest.relative_to(self.root)}")
                for package, target in found:
                    required = set(target.get("required-features", []))
                    missing = required - enabled_features(package, command)
                    if missing:
                        raise ValueError(f"Cargo {kind} {name!r} is missing required features {', '.join(sorted(missing))}")
                    targets.append(target)
        return targets


def _dependency_name(dependency: dict) -> str:
    return dependency["rename"] or dependency["name"]


def _has_feature(package: dict, feature: str, local: dict[Path, dict]) -> bool:
    prefix, slash, name = feature.partition("/")
    if not slash:
        return feature in package["features"]
    if not name or any(character in name for character in "/?:"):
        return False
    if prefix == package["name"]:
        return name in package["features"]
    dependency_name = prefix.removesuffix("?")
    for dependency in package["dependencies"]:
        if _dependency_name(dependency) != dependency_name:
            continue
        if prefix.endswith("?") and not dependency["optional"]:
            continue
        # --no-deps includes feature declarations for workspace members. Registry and
        # Git dependencies expose their names here, and Cargo resolves their feature sets.
        path = dependency.get("path")
        member = local.get(Path(path)) if path else None
        if member is None or name in member["features"]:
            return True
    return False


def enabled_features(package: dict, command: CargoCommand) -> set[str]:
    """Expand the features relevant to one package's required-features."""
    enabled: set[str] = set()
    aliases = package["features"]
    qualified = package["name"] + "/"
    pending = [feature.removeprefix(qualified) for feature in command.features]
    if "--all-features" in command.words:
        pending.extend(aliases)
    elif "--no-default-features" not in command.words and "default" in aliases:
        pending.append("default")
    dependencies = package["dependencies"]
    names = {_dependency_name(dependency) for dependency in dependencies}
    active = {_dependency_name(dependency) for dependency in dependencies if not dependency["optional"]}
    forwarded = {(_dependency_name(dependency), feature)
                 for dependency in dependencies for feature in dependency["features"]}
    while pending:
        feature = pending.pop()
        if feature in aliases and feature not in enabled:
            enabled.add(feature)
            pending.extend(aliases[feature])
        elif feature.startswith("dep:"):
            active.add(feature.removeprefix("dep:"))
        else:
            prefix, slash, name = feature.partition("/")
            dependency = prefix.removesuffix("?")
            if slash and dependency in names:
                forwarded.add((dependency, name))
                if prefix == dependency:
                    active.add(dependency)
                    if f"dep:{dependency}" in aliases.get(dependency, []):
                        pending.append(dependency)
    enabled.update(f"{dependency}/{feature}" for dependency, feature in forwarded if dependency in active)
    return enabled
