#!/usr/bin/env python3
"""Validate the Nara gallery manifest and build its static site."""

import argparse
from html import escape
import json
from pathlib import Path
import shutil
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.ci.cargo_commands import REPO
from tools.gallery.manifest import CATEGORIES, DEFAULT_MANIFEST, Entry, read_entries, validate_targets


HERE = Path(__file__).resolve().parent
WEB_FILES = ("index.html", "boot.js", "style.css", "game.js", "game_bg.wasm", "assets.manifest")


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
        if source.resolve() != target.resolve():
            shutil.copyfile(source, target)
        images.append({"url": url, "caption": _caption(entry, name), "primary": name == entry.primary_capture})
    demo = None
    source = web_demos / entry.slug if web_demos else None
    if entry.web_export and source and source.is_dir():
        missing = [name for name in WEB_FILES if not (source / name).is_file()]
        if missing or not (source / "packs").is_dir():
            raise ValueError(f"{entry.slug}: incomplete Web export in {source} (missing {missing or ['packs/']})")
        destination = output / "demos" / entry.slug
        if source.resolve() != destination.resolve():
            if destination.resolve().is_relative_to(source.resolve()):
                raise ValueError(f"{entry.slug}: gallery output is inside the Web export")
            shutil.copytree(source, destination, dirs_exist_ok=True)
        demo = f"demos/{entry.slug}/index.html"
    return {
        "slug": entry.slug, "title": entry.title, "category": entry.category,
        "description": entry.description, "features": entry.features,
        "command": "\n".join(filter(None, [entry.prepare, entry.run])),
        "images": images, "capture_size": entry.capture_size,
        "web_export": entry.web_export, "web_demo": demo,
    }


def _image_link(item: dict, image: dict, *, feature: bool = False) -> str:
    width, height = item["capture_size"]
    label = escape(image["caption"])
    url = image["url"]
    title = escape(item["title"])
    loading = "eager" if feature else "lazy"
    detail = f'<span class="feature-caption">{title}<span aria-hidden="true">↗</span></span>' if feature else ""
    return (f'<a class="capture" href="{url}" data-preview="{item["slug"]}" aria-label="Open {label}">'
            f'<img src="{url}" alt="{label}" width="{width}" height="{height}" loading="{loading}">'
            f"{detail}</a>")


def _card(item: dict) -> str:
    images = item["images"]
    primary = next((image for image in images if image["primary"]), images[0] if images else None)
    media = _image_link(item, primary) if primary else ""
    secondary = [_image_link(item, image) for image in images if image != primary]
    strip = f'<div class="capture-strip">{"".join(secondary)}</div>' if secondary else ""
    play = f'<a class="launch" href="{item["web_demo"]}">Launch WebGPU demo <span aria-hidden="true">↗</span></a>' if item["web_demo"] else ""
    return f"""<article class="card" id="{item['slug']}" data-card data-category="{escape(item['category'])}"
         data-webgpu="{str(item['web_export']).lower()}">
  {media}
  <div class="card-content">
    <p class="category">{escape(item['category'])}</p>
    <h3>{escape(item['title'])}</h3>
    <p>{escape(item['description'])}</p>
    {strip}
    {play}
    <details>
      <summary>Cargo command</summary>
      <pre><code>{escape(item['command'])}</code></pre>
      <button type="button" data-copy hidden>Copy command</button>
    </details>
  </div>
</article>"""


def _page(items: list[dict]) -> str:
    featured = next((item for item in items if item["slug"] == "render_foundry" and item["images"]), None)
    if featured is None:
        featured = next((item for item in items if item["images"]), None)
    image = _image_link(featured, featured["images"][0], feature=True) if featured else ""
    tabs = "\n".join(f'<button type="button" aria-pressed="{str(category == "All").lower()}" '
                     f'data-filter="{escape(category)}">{escape(category)}</button>'
                     for category in ("All", *CATEGORIES))
    cards = "\n".join(map(_card, items))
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
<body>
  <a class="skip" href="#examples">Skip to examples</a>
  <header class="topbar layout">
    <a class="wordmark" href="./" aria-label="Nara gallery home">NARA</a>
    <nav aria-label="Gallery">
      <a href="https://github.com/Latias94/nara">Source on GitHub</a>
      <button type="button" id="theme" hidden>Change theme</button>
    </nav>
  </header>
  <main class="layout" id="examples">
    <section class="hero" aria-labelledby="page-title">
      <div>
        <h1 id="page-title">Nara Example Gallery</h1>
        <p>Explore rendered scenes, run the examples with Cargo, or play an available WebGPU demo in your browser.</p>
      </div>
      {image}
    </section>
    <section class="catalog" aria-labelledby="catalog-title">
      <div class="catalog-heading">
        <h2 id="catalog-title">Browse examples</h2>
        <label class="search" hidden><span class="visually-hidden">Search examples</span>
          <input id="search" type="search" placeholder="Search examples" autocomplete="off">
        </label>
      </div>
      <div class="filters" role="group" aria-label="Filter by category" hidden>
        {tabs}
      </div>
      <p id="empty" role="status" hidden>No examples match your filters.</p>
      <div class="grid">
        {cards}
      </div>
    </section>
  </main>
  <footer class="layout"><a href="manifest.json">Gallery data (JSON)</a></footer>
  <dialog id="preview" aria-labelledby="preview-caption">
    <div class="preview-controls">
      <button type="button" id="preview-prev" aria-label="Previous screenshot">←</button>
      <button type="button" id="preview-next" aria-label="Next screenshot">→</button>
      <button type="button" id="preview-close" autofocus>Close</button>
    </div>
    <figure><img alt="" id="preview-image"><figcaption id="preview-caption"></figcaption></figure>
  </dialog>
  <p id="copy-status" class="visually-hidden" role="status"></p>
</body>
</html>
"""


def build(entries: list[Entry], output: Path, captures: Path = None, web_demos: Path = None) -> None:
    output.mkdir(parents=True, exist_ok=True)
    items = [_collect(entry, output, captures, web_demos) for entry in entries]
    (output / "index.html").write_text(_page(items), encoding="utf-8")
    manifest = {"schema_version": 1, "categories": CATEGORIES, "examples": items}
    (output / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    for filename in ("gallery.css", "gallery.js"):
        shutil.copyfile(HERE / filename, output / filename)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument("--check-only", action="store_true")
    output.add_argument("--out", type=Path)
    parser.add_argument("--captures-dir", type=Path)
    parser.add_argument("--web-demos-dir", type=Path, help="directory of exported bundles, one directory per slug")
    args = parser.parse_args()
    try:
        entries = read_entries(args.manifest)
        validate_targets(entries, REPO)
        if args.out:
            build(entries, args.out, args.captures_dir, args.web_demos_dir)
    except (OSError, ValueError) as error:
        parser.exit(1, f"Gallery failed: {error}\n")
    print(f"Validated {len(entries)} gallery entries")
    if args.out:
        print(f"Built gallery in {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
