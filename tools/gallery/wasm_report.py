#!/usr/bin/env python3
"""Measure a core WebAssembly module or merge gallery group size reports.

Section sizes include the section ID and encoded length. They sum to the file
size less the eight-byte header. Named custom sections are subsets of custom.
Compression and section counts always describe the final file. Unobserved
build stages are null, including wasm-opt when it was skipped.
"""

import argparse
import gzip
import json
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from typing import Optional


HEADER = b"\0asm\x01\0\0\0"
SECTION_NAMES = (
    "custom", "type", "import", "function", "table", "memory", "global",
    "export", "start", "element", "code", "data", "data_count", "tag",
)
# Tags precede globals, and data counts precede code, regardless of their IDs.
SECTION_ORDER = (1, 2, 3, 4, 5, 13, 6, 7, 8, 9, 12, 10, 11)


def _read_u32_leb128(data: bytes, offset: int, end: int) -> tuple[int, int]:
    value = 0
    for shift in range(0, 35, 7):
        if offset >= end:
            raise ValueError("truncated LEB128 integer in WebAssembly module")
        byte = data[offset]
        offset += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            if value > 0xFFFFFFFF:
                raise ValueError("invalid u32 LEB128 integer in WebAssembly module")
            return value, offset
    raise ValueError("overlong LEB128 integer in WebAssembly module")


def parse_sections(data: bytes) -> tuple[dict[str, int], dict[str, int]]:
    """Return encoded byte totals by section kind and by custom section name."""
    if not data.startswith(HEADER):
        raise ValueError("invalid WebAssembly module header")
    sections = dict.fromkeys(SECTION_NAMES, 0)
    custom = {}
    last_standard = -1
    offset = len(HEADER)
    while offset < len(data):
        start = offset
        section_id = data[offset]
        if section_id >= len(SECTION_NAMES):
            raise ValueError(f"invalid WebAssembly section id {section_id}")
        size, payload = _read_u32_leb128(data, offset + 1, len(data))
        offset = payload + size
        if offset > len(data):
            raise ValueError("truncated WebAssembly section")
        if section_id:
            position = SECTION_ORDER.index(section_id)
            if position <= last_standard:
                raise ValueError(f"duplicate or out-of-order WebAssembly section {section_id}")
            if not size:
                raise ValueError(f"empty WebAssembly section {section_id}")
            last_standard = position
        encoded = offset - start
        sections[SECTION_NAMES[section_id]] += encoded
        if section_id == 0:
            length, name_start = _read_u32_leb128(data, payload, offset)
            if name_start + length > offset:
                raise ValueError("truncated WebAssembly custom section name")
            name = data[name_start:name_start + length].decode("utf-8")
            custom[name] = custom.get(name, 0) + encoded
    return sections, custom


def _brotli_size(data: bytes) -> Optional[int]:
    # Match the quality and window used by nara_cook's Web delivery.
    try:
        import brotli

        return len(brotli.compress(data, quality=9, lgwin=22))
    except ModuleNotFoundError as error:
        if error.name != "brotli":
            print(f"Warning: Python Brotli unavailable: {error}", file=sys.stderr)
    except Exception as error:
        print(f"Warning: Python Brotli failed: {error}", file=sys.stderr)

    try:
        executable = shutil.which("brotli")
        if not executable:
            return None
        result = subprocess.run([executable, "-q", "9", "-w", "22", "-c"],
                                input=data, capture_output=True, check=True)
        return len(result.stdout)
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"Warning: Brotli CLI failed: {error}", file=sys.stderr)
        return None


def wasm_report(wasm: Path, *, slug: Optional[str] = None, features: Optional[list[str]] = None,
                cargo_wasm_bytes: Optional[int] = None, bindgen_wasm_bytes: Optional[int] = None,
                optimized: bool = False, bootstrap_asset_bytes: int = 0) -> dict:
    data = wasm.read_bytes()
    sections, custom = parse_sections(data)
    return {
        "slug": slug or wasm.stem,
        "features": features or [],
        "cargo_wasm_bytes": cargo_wasm_bytes,
        "bindgen_wasm_bytes": bindgen_wasm_bytes,
        "optimized_wasm_bytes": len(data) if optimized else None,
        "raw_wasm_bytes": len(data),
        **{f"{name}_section_bytes": size for name, size in sections.items()},
        "name_section_bytes": custom.get("name", 0),
        "custom_sections": custom,
        "gzip_bytes": len(gzip.compress(data, compresslevel=9, mtime=0)),
        "brotli_bytes": _brotli_size(data),
        "bootstrap_asset_bytes": bootstrap_asset_bytes,
    }


def report_path(root: Path, group: str = "") -> Path:
    suffix = f"-{group}" if group else ""
    return root / f"wasm-size-report{suffix}.json"


def write_report(destination: Path, rows: list[dict]) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=".report-", dir=destination.parent) as directory:
        path = Path(directory) / destination.name
        path.write_text(json.dumps({"examples": rows}, indent=2) + "\n", encoding="utf-8")
        path.replace(destination)


def merge_reports(directory: Path, destination: Path) -> None:
    rows = {}
    for path in sorted(directory.glob("wasm-size-report-*.json")):
        report = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(report, dict) or not isinstance(report.get("examples"), list):
            raise ValueError(f"invalid Wasm size report: {path.name}")
        for row in report["examples"]:
            slug = row.get("slug") if isinstance(row, dict) else None
            if not isinstance(slug, str) or not slug:
                raise ValueError(f"invalid slug in {path.name}")
            if slug in rows:
                raise ValueError(f"duplicate slug {slug!r} in {path.name}")
            rows[slug] = row
    if not rows:
        raise ValueError(f"no Wasm group reports in {directory}")
    missing = {wasm.parent.name for wasm in directory.glob("*/game_bg.wasm")} - rows.keys()
    if missing:
        raise ValueError(f"missing Wasm size reports for {sorted(missing)}")
    write_report(destination, [rows[slug] for slug in sorted(rows)])


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("wasm", type=Path, nargs="?")
    source.add_argument("--merge", type=Path, metavar="DIR", help="Merge group reports from DIR")
    parser.add_argument("--out", type=Path, help="Destination JSON file for --merge")
    args = parser.parse_args()
    if bool(args.merge) != bool(args.out):
        parser.error("--merge and --out must be used together")
    try:
        if args.merge:
            merge_reports(args.merge, args.out)
        else:
            print(json.dumps(wasm_report(args.wasm), indent=2))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
