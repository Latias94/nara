"""Plan minimal feature checks for the root package. Only --check builds targets."""

import argparse
import csv
import json
from pathlib import Path
import shlex
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[2]
KINDS = ("example", "test")


def plan(metadata, names=(), kinds=()):
    packages = [p for p in metadata["packages"] if p["name"] == "nara"]
    if len(packages) != 1:
        raise ValueError("expected one root package named nara")
    rows = []
    for target in packages[0]["targets"]:
        name = target["name"]
        if names and name not in names:
            continue
        for kind in KINDS:
            if kind not in target["kind"] or (kinds and kind not in kinds):
                continue
            features = target.get("required-features", [])
            command = ["cargo", "check", "--locked", "-p", "nara", "--no-default-features"]
            if features:
                command.extend(["--features", ",".join(features)])
            command.extend(["--" + kind, name])
            rows.append(dict(kind=kind, name=name, required_features=features, command=command))
    missing = set(names).difference(row["name"] for row in rows)
    if missing:
        raise ValueError("unknown target for selected kinds: " + ", ".join(sorted(missing)))
    return sorted(rows, key=lambda row: (row["kind"], row["name"]))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--metadata-json", type=Path, help="read offline Cargo metadata")
    parser.add_argument("--json", action="store_true", help="emit JSON with argv arrays instead of CSV")
    parser.add_argument("--check", action="store_true", help="execute the plan sequentially")
    parser.add_argument("--target-name", action="append", default=[])
    parser.add_argument("--kind", choices=KINDS, action="append", default=[])
    args = parser.parse_args(argv)
    try:
        if args.metadata_json:
            data = args.metadata_json.read_text(encoding="utf-8-sig")
        else:
            data = subprocess.check_output(
                ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"], cwd=ROOT
            )
        rows = plan(json.loads(data), args.target_name, args.kind)
        if args.json:
            print(json.dumps(rows, indent=2))
        else:
            writer = csv.writer(sys.stdout, lineterminator="\n")
            writer.writerow(["kind", "name", "required_features", "command"])
            for row in rows:
                writer.writerow([row["kind"], row["name"], ",".join(row["required_features"]),
                                 shlex.join(row["command"])])
        if args.check:
            sys.stdout.flush()
            for row in rows:
                subprocess.run(row["command"], cwd=ROOT, stdout=sys.stderr, check=True)
    except subprocess.CalledProcessError as exc:
        return exc.returncode
    except (OSError, ValueError, KeyError, TypeError) as exc:
        parser.error(str(exc))
    return 0


if __name__ == "__main__":
    sys.exit(main())
