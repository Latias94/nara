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
    source = web_demos / entry.slug if web_demos else None
    if entry.web_export and source and source.exists():
        try:
            validate_web_bundle(source)
        except (OSError, ValueError) as error:
            raise ValueError(f"{entry.slug}: incomplete Web export: {error}") from error
        shutil.copytree(source, output / "demos" / entry.slug)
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
    return (f'<a class="capture" href="{url}" data-preview="example-{item["slug"]}" aria-label="Open {label}">'
            f'<img src="{url}" alt="{label}" width="{width}" height="{height}" loading="{loading}">'
            f"{detail}</a>")


def _card(item: dict) -> str:
    images = item["images"]
    primary = next((image for image in images if image["primary"]), images[0] if images else None)
    media = _image_link(item, primary) if primary else ""
    secondary = [_image_link(item, image) for image in images if image != primary]
    strip = f'<div class="capture-strip">{"".join(secondary)}</div>' if secondary else ""
    play = f'<a class="launch" href="{item["web_demo"]}">Launch WebGPU demo <span aria-hidden="true">↗</span></a>' if item["web_demo"] else ""
    if not play and item["web_export"]:
        play = '<p>Supports WebGPU export; no playable demo in this build.</p>'
    return f"""<article class="card" id="example-{item['slug']}" data-card data-slug="{item['slug']}"
         data-category="{escape(item['category'])}" data-web-export="{str(item['web_export']).lower()}"
         data-web-demo="{str(bool(item['web_demo'])).lower()}">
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


def _page(items: list[dict], commit: str) -> str:
    featured = next((item for item in items if item["slug"] == "render_foundry" and item["images"]), None)
    if featured is None:
        featured = next((item for item in items if item["images"]), None)
    image = _image_link(featured, featured["images"][0], feature=True) if featured else ""
    tabs = "\n".join(f'<button type="button" aria-pressed="{str(category == "All").lower()}" '
                     f'data-filter="{escape(category)}">'
                     f'{"Playable WebGPU" if category == "WebGPU" else escape(category)}</button>'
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
      <a href="{SOURCE_URL}">Source on GitHub</a>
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
      <div class="filters" role="group" aria-label="Filter examples" hidden>
        {tabs}
      </div>
      <p id="empty" role="status" hidden>No examples match your filters.</p>
      <div class="grid">
        {cards}
      </div>
    </section>
  </main>
  <footer class="layout"><a href="manifest.json">Gallery data (JSON)</a> ·
    Source commit <a href="{SOURCE_URL}/commit/{commit}"><code>{commit[:12]}</code></a>
  </footer>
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
