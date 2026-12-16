"""Validate the local files referenced by a Nara Web export before publishing it."""

from html.parser import HTMLParser
import json
from pathlib import Path
import re
import struct
from urllib.parse import unquote, urlsplit


WEB_FILES = ("index.html", "boot.js", "style.css", "game.js", "game_bg.wasm")
NMAN_HEADER = struct.Struct("<4sI32xII")
NMAN_PACK = struct.Struct("<Q32sII")
NMAN_INDEX_ROW = 44
MANIFEST_LIMIT = 16 * 1024 * 1024
MODULE_IMPORT = re.compile(
    r'''(?:(?:^|;)[ \t]*(?:import|export)\b(?:[^;"'`]*?\bfrom\s*)?\s*|\bimport\s*\(\s*)'''
    r'''(["'\x60])([^"'\x60\r\n]*)\1''',
    re.MULTILINE,
)


def _nonempty_file(path: Path) -> int:
    if not path.is_file():
        raise ValueError(f"missing file {path}")
    length = path.stat().st_size
    if not length:
        raise ValueError(f"empty file {path}")
    return length


def _reference(root: Path, parent: Path, url: str) -> Path:
    parts = urlsplit(url)
    path = unquote(parts.path)
    if parts.netloc or parts.scheme or not path or path.startswith("/") or any(char in path for char in "\\:\0"):
        raise ValueError(f"expected a relative asset URL, got {url!r}")
    target = (parent / path).resolve()
    if not target.is_relative_to(root):
        raise ValueError(f"asset reference escapes Web export: {url!r}")
    _nonempty_file(target)
    return target


class _LaunchPage(HTMLParser):
    def __init__(self, root: Path):
        super().__init__()
        self.root = root
        self.modules = set()
        self.boot_loaded = False

    def handle_starttag(self, tag, attrs):
        attributes = dict(attrs)
        if tag == "base" and "href" in attributes:
            raise ValueError("index.html must use bundle-relative URLs")
        if tag == "script" and attributes.get("src"):
            script = _reference(self.root, self.root, attributes["src"])
            if attributes.get("type") == "module":
                self.modules.add(script)
                if script == self.root / "boot.js":
                    self.boot_loaded = True
        elif tag == "link" and attributes.get("rel") == "stylesheet" and attributes.get("href"):
            _reference(self.root, self.root, attributes["href"])
        elif tag == "meta" and attributes.get("name") in {"nara-asset-manifest", "nara-boot-module"}:
            target = _reference(self.root, self.root, attributes.get("content") or "")
            if attributes["name"] == "nara-boot-module":
                self.modules.add(target)
            elif target != self.root / "assets.manifest":
                raise ValueError("index.html must use the bundled assets.manifest")


def _validate_asset_manifest(root: Path) -> None:
    with (root / "assets.manifest").open("rb") as stream:
        data = stream.read(MANIFEST_LIMIT + 1)
    if not NMAN_HEADER.size <= len(data) <= MANIFEST_LIMIT:
        raise ValueError("invalid assets.manifest length")
    magic, version, packs, products = NMAN_HEADER.unpack_from(data)
    end = len(data) - products * NMAN_INDEX_ROW
    offset = NMAN_HEADER.size
    if magic != b"NMAN" or version != 1 or not 0 < packs <= (end - offset) // NMAN_PACK.size:
        raise ValueError("invalid assets.manifest header")
    for _ in range(packs):
        if offset + NMAN_PACK.size > end:
            raise ValueError("truncated pack descriptor in assets.manifest")
        length, digest, _, dependencies = NMAN_PACK.unpack_from(data, offset)
        offset += NMAN_PACK.size + 4 * dependencies
        pack = root / "packs" / f"{digest.hex()}.npak"
        if _nonempty_file(pack) != length:
            raise ValueError(f"pack length does not match assets.manifest: {pack.name}")
    if offset != end:
        raise ValueError("invalid assets.manifest descriptor or index length")


def _validate_json_manifest(root: Path) -> set[Path]:
    referenced = set()
    metadata = root / "manifest.json"
    if not metadata.exists():
        return referenced
    document = json.loads(metadata.read_text(encoding="utf-8"))
    if not isinstance(document, dict):
        raise ValueError("expected an object in Web export manifest.json")
    for field in ("packs", "assets"):
        entries = document.get(field, [])
        if not isinstance(entries, list):
            raise ValueError(f"expected a list for manifest.json {field}")
        for entry in entries:
            url = entry.get("path") if isinstance(entry, dict) else entry
            if not isinstance(url, str):
                raise ValueError(f"expected an asset path in manifest.json {field}")
            referenced.add(_reference(root, root, url))
    return referenced


def _read_u32_leb128(data: bytes, offset: int) -> tuple[int, int]:
    value = 0
    shift = 0
    for _ in range(5):
        if offset >= len(data):
            raise ValueError("truncated LEB128 integer in WebAssembly module")
        byte = data[offset]
        offset += 1
        value |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return value, offset
        shift += 7
    raise ValueError("overlong LEB128 integer in WebAssembly module")


def _validate_wasm(wasm: Path) -> None:
    data = wasm.read_bytes()
    if len(data) <= 8 or data[:8] != b"\0asm\x01\0\0\0":
        raise ValueError(f"invalid or empty WebAssembly module: {wasm.name}")
    offset = 8
    sections = 0
    while offset < len(data):
        section_id = data[offset]
        offset += 1
        if section_id > 12:
            raise ValueError(f"invalid WebAssembly section id {section_id} in {wasm.name}")
        size, offset = _read_u32_leb128(data, offset)
        if offset + size > len(data):
            raise ValueError(f"truncated WebAssembly section in {wasm.name}")
        offset += size
        sections += 1
    if sections == 0:
        raise ValueError(f"empty WebAssembly module: {wasm.name}")


def _validate_game_exports(game_js: Path, kind: str) -> None:
    source = game_js.read_text(encoding="utf-8")
    entrypoint = "nara_example_start" if kind == "example" else "nara_segmented_start"
    default_direct = re.search(r"\bexport\s+default\b", source)
    default_alias = re.search(r"\bexport\s*\{[^}]*\bas\s+default\b[^}]*\}", source)
    if not (default_direct or default_alias):
        raise ValueError(f"{game_js.name} must export a default Wasm initializer")
    exported_fn = re.search(rf"\bexport\s+(?:async\s+)?function\s+{entrypoint}\b", source)
    exported_list = re.search(rf"\bexport\s*\{{[^}}]*\b{entrypoint}\b[^}}]*\}}", source)
    if not (exported_fn or exported_list):
        raise ValueError(f"{game_js.name} must export {entrypoint} for {kind} Web delivery")


def validate_web_bundle(root: Path, *, kind: str = "project") -> set[Path]:
    """Validate all local references and return resolved manifest.json asset paths."""
    if kind not in ("project", "example"):
        raise ValueError(f"unknown Web export kind: {kind!r}")
    if root.is_symlink() or root.resolve() != root.parent.resolve() / root.name:
        raise ValueError(f"Web export must not be symlinked: {root}")
    root = root.resolve()
    for path in root.rglob("*"):
        if path.is_symlink() or path.resolve() != path:
            raise ValueError(f"Web exports must be self-contained, not symlinked: {path}")
    for name in WEB_FILES:
        _nonempty_file(root / name)
    _validate_wasm(root / "game_bg.wasm")
    _validate_game_exports(root / "game.js", kind)
    page = _LaunchPage(root)
    page.feed((root / "index.html").read_text(encoding="utf-8"))
    page.close()
    if not page.boot_loaded:
        raise ValueError("index.html must load boot.js as a module")
    if kind == "project":
        _nonempty_file(root / "assets.manifest")
        _validate_asset_manifest(root)
    referenced = _validate_json_manifest(root)
    modules = page.modules | {root / "game.js"}
    visited = set()
    while modules:
        module = modules.pop()
        if module in visited:
            continue
        visited.add(module)
        for _, url in MODULE_IMPORT.findall(module.read_text(encoding="utf-8")):
            if not url.startswith(("./", "../")):
                raise ValueError(f"expected a relative module import, got {url!r}")
            modules.add(_reference(root, module.parent, url))
    return referenced
