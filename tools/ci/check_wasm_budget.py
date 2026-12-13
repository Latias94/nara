#!/usr/bin/env python3
"""Enforce Web export size budgets for raw Wasm, Brotli, and gzip."""

import argparse
from dataclasses import dataclass
import os
from pathlib import Path
import sys


FILES = ("game_bg.wasm", "game_bg.wasm.br", "game_bg.wasm.gz")
# Measured on Rust 1.100.0 with wasm-bindgen 0.2.130 and wasm-opt 130 (-Os).
# Night Relay: 32,281,479 / 10,674,874 / 12,951,889 bytes.
# Relay Vault: 37,329,872 / 11,661,407 / 14,568,113 bytes.
BUDGETS = {
    "reference-game": (38_000_000, 12_500_000, 15_200_000),
    "reference-game-3d": (44_000_000, 13_700_000, 17_100_000),
}


@dataclass(frozen=True)
class SizeCheck:
    filename: str
    budget: int
    size: int = 0
    error: str = ""


def check_budget(project: str, directory: Path) -> list[SizeCheck]:
    results = []
    for filename, budget in zip(FILES, BUDGETS[project]):
        path = directory / filename
        if not path.is_file():
            results.append(SizeCheck(filename, budget, error="Missing file"))
            continue
        size = path.stat().st_size
        if size == 0:
            error = "Empty file"
        elif size > budget:
            error = f"Over budget by {size - budget:,} bytes"
        else:
            error = ""
        results.append(SizeCheck(filename, budget, size, error))
    return results


def markdown(project: str, checks: list[SizeCheck], optimizer: str) -> str:
    lines = [f"### Web executable size budget for {project}", ""]
    if optimizer:
        # Keep only the actual tool version line in the Markdown report.
        lines.extend((f"Optimizer version `{optimizer.splitlines()[0].replace('`', '')}`", ""))
    lines.extend(("| File | Size (bytes) | Limit (bytes) | Result |", "| --- | ---: | ---: | --- |"))
    for check in checks:
        size = "—" if check.error == "Missing file" else f"{check.size:,}"
        outcome = check.error or "Pass"
        lines.append(f"| `{check.filename}` | {size} | {check.budget:,} | {outcome} |")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project", choices=BUDGETS)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("--wasm-opt-version", default="")
    args = parser.parse_args()
    try:
        checks = check_budget(args.project, args.bundle)
        report = markdown(args.project, checks, args.wasm_opt_version)
        print(report, end="")
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with Path(summary).open("a", encoding="utf-8") as file:
                file.write(report + "\n")
    except OSError as error:
        parser.exit(1, f"Wasm size check failed: {error}\n")
    return int(any(check.error for check in checks))


if __name__ == "__main__":
    sys.exit(main())
