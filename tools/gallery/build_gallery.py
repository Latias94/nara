#!/usr/bin/env python3
"""Validate the Nara gallery manifest and build its static site."""

import argparse
from html import escape
import json
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from urllib.parse import quote

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import REPO
from tools.gallery.manifest import CATEGORIES, DEFAULT_MANIFEST, Entry, read_entries, validate_targets
from tools.gallery.web_bundle import validate_web_bundle


HERE = Path(__file__).resolve().parent
SOURCE_URL = "https://github.com/Latias94/nara"


def _caption(entry: Entry, filename: str) -> str:
    subject = Path(filename).stem.replace("_", " ")
    return f"{entry.title} · {subject}"


def _collect(entry: Entry, output: Path, captures: Path, web_demos: Path) -> dict:
    images = []
    for name in entry.captures():
        source = captures / entry.slug / name if captures else None
        if source is None or not source.is_file():
            continue
        url = f"captures/{entry.slug}/{name}"
        target = output / url
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, target)
        images.append({"url": url, "caption": _caption(entry, name), "primary": name == entry.primary_capture})
    demo = None
    wasm_bytes = None
    source = web_demos / entry.slug if web_demos else None
    if entry.web_export and source and (source.exists() or source.is_symlink()):
        try:
            referenced = validate_web_bundle(source, kind=entry.export_kind)
            # Pages negotiates compression on the original URL. An explicit
            # manifest reference still needs its own file in the published site.
            unused = {name for name in ("game_bg.wasm.br", "game_bg.wasm.gz")
                      if (source / name).resolve() not in referenced}

            def skip_sidecars(directory, _names):
                return unused if Path(directory) == source else set()

            published = output / "demos" / entry.slug
            shutil.copytree(source, published, ignore=skip_sidecars)
            validate_web_bundle(published, kind=entry.export_kind)
        except (OSError, ValueError) as error:
            raise ValueError(f"{entry.slug}: incomplete Web export: {error}") from error
        wasm_bytes = (published / "game_bg.wasm").stat().st_size
        demo = f"demos/{entry.slug}/index.html"
    return {
        "slug": entry.slug, "title": entry.title, "category": entry.category,
        "description": entry.description, "features": entry.features,
        "command": "\n".join(filter(None, [entry.prepare, entry.run])),
        "images": images, "capture_size": entry.capture_size,
        "web_export": entry.web_export, "web_demo": demo, "wasmBytes": wasm_bytes,
        "controls": entry.controls, "source": entry.source,
        "web_kind": entry.export_kind, "web_group": entry.web_group,
    }


def _image_link(item: dict, image: dict, *, feature: bool = False) -> str:
    width, height = item["capture_size"]
    label = escape(image["caption"])
    url = image["url"]
    loading = "eager" if feature else "lazy"
    return (f'<a class="capture" href="{url}" data-preview="example-{item["slug"]}" aria-label="Open {label}">'
            f'<img src="{url}" alt="{label}" width="{width}" height="{height}" loading="{loading}"></a>')


def _landscape() -> str:
    # A wireframe landscape for builds without the optional capture artifacts.
    lines = ''.join(f'<path d="M0 {190+i*5} Q230 {45+i*13} 420 {198+i*5} T740 {155+i*7} '
                    f'T1080 {107+i*8} T1440 {189+i*4}"/>' for i in range(36))
    return f"""<svg class="landscape" viewBox="0 0 1200 360" preserveAspectRatio="xMaxYMid slice" aria-hidden="true">
      <circle cx="860" cy="148" r="88" fill="currentColor"/>
      <g fill="none" stroke="currentColor" opacity=".65">{lines}</g></svg>"""


def _card(item: dict, commit: str) -> str:
    slug = item["slug"]
    images = item["images"]
    demo = item["web_demo"]
    media = _image_link(item, images[0]) if images else '<div class="placeholder">No capture</div>'
    strip = ''.join(_image_link(item, image) for image in images[1:])
    badge = '<span class="live">WebGPU</span>' if demo else ''
    source = item["source"]
    source_url = ""
    if source:
        kind = "tree" if (REPO / source).is_dir() else "blob"
        source_url = f"{SOURCE_URL}/{kind}/{commit}/{quote(source)}"
    action = (f'<a class="launch" data-route="{slug}" href="{demo}">Run in Gallery →</a>' if demo else
              f'<a class="launch enhanced" data-route="{slug}" href="#example-{slug}">View example →</a>')
    return f"""<article class="card" id="example-{slug}" data-card data-slug="{slug}"
         data-category="{escape(item['category'])}" data-web-export="{str(item['web_export']).lower()}"
         data-web-demo="{str(bool(demo)).lower()}" data-kind="{item['web_kind']}"
         data-size="{' / '.join(map(str, item['capture_size']))}" data-controls="{escape(item['controls'])}"
         data-source="{escape(source_url)}" data-features="{escape(' '.join(item['features']))}">
  <div class="cover">{media}{badge}</div>
  <div class="card-content">
    <span class="category">{escape(item['category'])}</span>
    <h3>{escape(item['title'])}</h3>
    <p>{escape(item['description'])}</p>
    <div class="capture-strip">{strip}</div>
    {action}
    <details>
      <summary>Cargo command</summary>
      <pre><code>{escape(item['command'])}</code></pre>
      <button type="button" data-copy class="enhanced">Copy command</button>
    </details>
  </div>
</article>"""


def _group(category: str, items: list[dict]) -> str:
    links = []
    for item in items:
        if item["category"] == category:
            slug = item["slug"]
            dot = '<span class="dot" aria-label="Playable WebGPU"></span>' if item["web_demo"] else ''
            links.append(f'<a href="#example-{slug}" data-route="{slug}">{escape(item["title"])}{dot}</a>')
    return f'<section class="group"><h2>{escape(category)}</h2>{"".join(links)}</section>'


def _hero(items: list[dict]) -> str:
    scenes = {item["slug"]: item for item in items if item["images"]}
    featured = scenes.get("ghibli_seasons") or scenes.get("render_foundry") or next(iter(scenes.values()), None)
    media = _image_link(featured, featured["images"][0], feature=True) if featured else _landscape()
    title = escape(featured["title"]) if featured else "Nara examples"
    eyebrow = "Featured scene" if featured else "Nara Engine"
    action = '<a class="primary" href="#examples">Browse examples ↓</a>'
    if featured and featured["web_demo"]:
        action = (f'<a class="primary" data-route="{featured["slug"]}" href="{featured["web_demo"]}">'
                  'Launch flagship WebGPU demo →</a>')
    return f"""<section class="hero" aria-labelledby="page-title">
      {media}
      <div><span class="category">{eyebrow}</span>
        <h1 id="page-title">{title}</h1>
        <p>Explore Nara’s rendering, physics and UI through playable WebGPU demos and captured scenes.</p>
        {action}
      </div>
    </section>"""


def _page(items: list[dict], commit: str) -> str:
    categories = [category for category in CATEGORIES if any(item["category"] == category for item in items)]
    groups = "\n".join(_group(category, items) for category in categories)
    tabs = "\n".join(f'<button aria-pressed="{str(category == "All").lower()}" '
                     f'data-filter="{escape(category)}">{escape(category)}</button>'
                     for category in ("All", *categories))
    cards = "\n".join(_card(item, commit) for item in items)
    playable = sum(bool(item["web_demo"]) for item in items)
    return f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="description" content="Playable WebGPU demos, Rust commands, and rendered scenes from the Nara game engine.">
  <title>Nara Example Gallery</title>
  <link rel="stylesheet" href="gallery.css">
  <script src="gallery.js" defer></script>
</head>
<body id="overview">
  <a class="skip" href="#main">Skip to content</a>
  <header class="topbar">
    <a class="wordmark" href="#overview" aria-label="Nara gallery home">
      <svg aria-hidden="true" width="32" height="26" viewBox="0 0 32 26" fill="currentColor">
        <path d="M0 25 11 1h5l6 13 5-13h5L22 25h-2L13.5 10 7 25z"/></svg>NARA</a>
    <span class="badge">Examples</span>
    <button id="menu" class="enhanced" aria-expanded="false" aria-controls="sidebar">☰ Examples</button>
    <span id="count" role="status">{len(items)} examples · {playable} WebGPU</span>
    <nav aria-label="Gallery">
      <a href="#overview">Overview</a>
      <a href="{SOURCE_URL}">GitHub ↗</a>
      <button id="theme" class="enhanced">Light</button>
    </nav>
  </header>
  <div id="shade" hidden></div>
  <aside id="sidebar" aria-label="Examples">
    <div class="tools enhanced">
      <label class="search">
        <svg width="18" height="18" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true">
          <circle cx="8" cy="8" r="6"/><path d="m13 13 5 5"/></svg>
        <input id="search" type="search" aria-label="Search examples" placeholder="Search examples" autocomplete="off">
        <kbd>/</kbd>
      </label>
      <div class="quick" role="group" aria-label="Availability">
        <button data-mode="all" aria-pressed="true">All</button>
        <button data-mode="playable" aria-pressed="false">Playable WebGPU</button>
      </div>
    </div>
    <nav aria-label="Example categories">
      <a href="#overview" aria-current="page"><span aria-hidden="true">▦</span> Overview</a>
      {groups}
      <p id="no-links" hidden>No matching examples.</p>
    </nav>
  </aside>
  <main id="main" tabindex="-1">
    <div id="overview-view">
      {_hero(items)}
      <section id="examples" aria-labelledby="catalog-title">
        <h2 id="catalog-title">Browse examples</h2>
        <div class="filters enhanced" role="group" aria-label="Filter by category">{tabs}</div>
        <p id="empty" role="status" hidden>No examples match your filters.</p>
        <div class="grid">{cards}</div>
      </section>
    </div>
    <section id="stage" aria-labelledby="stage-title" hidden>
      <div class="row"><div><a href="#overview">Overview</a> / <span id="breadcrumb"></span></div>
        <nav aria-label="Switch example"><a id="prev">← Prev</a><a id="next">Next →</a></nav></div>
      <div class="row stage-header">
        <h2 id="stage-title" tabindex="-1"></h2><span id="status"></span>
        <div class="actions">
          <button id="reload">Reload</button><button id="fullscreen">Fullscreen</button>
          <a id="standalone" target="_blank" rel="noopener">Open standalone ↗</a>
        </div>
      </div>
      <p id="notice" role="status" hidden></p>
      <div class="stage-viewport">
        <div id="poster"></div>
        <div id="loading" role="status" hidden>
          <span id="loading-text">Starting WebGPU demo…</span>
          <div class="progress-track"><div id="loading-bar" class="indeterminate"></div></div>
          <span id="loading-elapsed" hidden></span>
        </div>
      </div>
      <div id="controls" hidden><strong>Controls</strong> <kbd></kbd></div>
      <p id="description"></p>
      <div class="row"><div id="features"></div><a id="source">View source on GitHub ↗</a></div>
      <section id="captures"><h3>Captures</h3><div class="capture-strip"></div></section>
      <section id="local"><div class="row"><h3>Run locally</h3><button data-copy>Copy command</button></div>
        <pre><code></code></pre></section>
    </section>
    <footer><a href="manifest.json">Gallery data (JSON)</a> ·
      Source commit <a href="{SOURCE_URL}/commit/{commit}"><code>{commit[:12]}</code></a>
    </footer>
  </main>
  <dialog id="preview" aria-labelledby="preview-caption">
    <div class="preview-controls">
      <button id="preview-prev" aria-label="Previous screenshot">←</button>
      <button id="preview-next" aria-label="Next screenshot">→</button>
      <button id="preview-close" autofocus>Close</button>
    </div>
    <figure><img alt="" id="preview-image"><figcaption id="preview-caption"></figcaption></figure>
  </dialog>
  <p id="copy-status" class="visually-hidden" role="status"></p>
</body>
</html>
"""


def _site_output(output: Path, *sources: Path) -> Path:
    output = output.parent.resolve() / output.name
    if not output.name or output.is_symlink() or output.resolve() != output:
        raise ValueError(f"gallery output must not be a symlink or a filesystem root: {output}")
    for source in sources:
        if source and (output.is_relative_to(source.resolve()) or source.resolve().is_relative_to(output)):
            raise ValueError(f"gallery output must not overlap an input directory: {source}")
    if output.exists():
        if not output.is_dir():
            raise ValueError(f"gallery output is not a directory: {output}")
        if any(output.iterdir()):
            manifest = output / "manifest.json"
            data = json.loads(manifest.read_text(encoding="utf-8")) if manifest.is_file() else None
            if not isinstance(data, dict) or not {"schema_version", "categories", "examples"} <= data.keys():
                raise ValueError(f"refusing to replace a non-gallery directory: {output}")
    return output


def build(entries: list[Entry], output: Path, captures: Path = None, web_demos: Path = None,
          *, require_web_demos: bool = False) -> None:
    output = _site_output(output, captures, web_demos)
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO, text=True).strip()
    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix=f".{output.name}-", dir=output.parent) as directory:
        staging = Path(directory).resolve()
        site = staging / "site"
        site.mkdir()
        items = [_collect(entry, site, captures, web_demos) for entry in entries]
        if require_web_demos:
            if not any(item["web_demo"] for item in items):
                raise ValueError("no launchable WebGPU demos were supplied")
            if any(item["slug"] == "first_game" and item["web_export"] and not item["web_demo"] for item in items):
                raise ValueError("the launchable First Game Web export is required")
        (site / "index.html").write_text(_page(items, commit), encoding="utf-8")
        manifest = {"schema_version": 1, "commit": commit, "categories": CATEGORIES, "examples": items}
        (site / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        for filename in ("gallery.css", "gallery.js"):
            shutil.copyfile(HERE / filename, site / filename)
        previous = output.parent / f"{staging.name}.previous"
        if staging.parent != output.parent or previous.resolve() != previous or previous.exists():
            raise ValueError(f"invalid gallery staging path: {staging}")
        if output.exists():
            output.rename(previous)
        try:
            site.rename(output)
        except OSError:
            if previous.exists():
                previous.rename(output)
            raise
        if previous.exists():
            shutil.rmtree(previous)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument("--check-only", action="store_true")
    output.add_argument("--out", type=Path)
    parser.add_argument("--captures-dir", type=Path)
    parser.add_argument("--web-demos-dir", type=Path, help="directory of exported bundles, one directory per slug")
    parser.add_argument("--require-web-demos", action="store_true", help="require playable demos, including First Game if listed")
    args = parser.parse_args()
    if args.require_web_demos and not args.out:
        parser.error("--require-web-demos requires --out")
    try:
        entries = read_entries(args.manifest)
        validate_targets(entries, REPO)
        if args.out:
            build(entries, args.out, args.captures_dir, args.web_demos_dir, require_web_demos=args.require_web_demos)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Gallery failed: {error}\n")
    print(f"Validated {len(entries)} gallery entries")
    if args.out:
        print(f"Built gallery in {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
