"""Check the v2 dependency boundaries and keep retired patterns out of new Rust code."""

from collections import defaultdict
from pathlib import Path
import re
import subprocess
import tomllib


LOCKFILES = (
    "Cargo.lock",
    "crates/nara_editor/Cargo.lock",
    "reference-game/Cargo.lock",
    "reference-game-3d/Cargo.lock",
    "examples/shared-viewport/Cargo.lock",
)


def packages(*arguments, edges="normal,build"):
    tree = subprocess.check_output(
        ["cargo", "tree", "--locked", "--color=never", "--edges", edges,
         "--prefix", "none", *arguments],
        text=True,
    )
    return {line.split()[0] for line in tree.splitlines() if line.strip()}


def check_dependencies(package, forbidden, *features, edges="normal,build"):
    graph = packages("-p", package, *features, edges=edges) - {package}
    unexpected = sorted(name for name in graph if forbidden.match(name))
    if unexpected:
        raise SystemExit(f"{package} includes forbidden packages: {', '.join(unexpected)}")


def check_game_ui(package, *features):
    expected = {f"fret-{crate}" for crate in ("core", "data", "render", "wgpu", "widgets")}
    graph = packages("-p", package, *features, edges="normal")
    missing = sorted(expected - graph)
    if missing:
        raise SystemExit(f"{package} is missing hostless UI packages: {', '.join(missing)}")


def check_play_features(*arguments, development=False):
    graph = subprocess.check_output(
        ["cargo", "tree", "--locked", "--color=never", "--edges", "normal,build",
         "--prefix", "none", "--format", "{p}|{f}", *arguments],
        text=True,
    )
    play = {"nara_core/dev-channel", "nara_window/supervised-play"}
    found = set()
    for line in graph.splitlines():
        package, features = line.removesuffix(" (*)").rsplit("|", 1)
        name = package.split(maxsplit=1)[0]
        found.update(f"{name}/{feature}" for feature in features.split(","))
    authoring = found & {"nara_asset/authoring", "nara_asset/cook"}
    if authoring and not development:
        raise SystemExit(f"Unexpected asset features for {' '.join(arguments)}: {sorted(authoring)}")
    found &= play
    if found != (play if development else set()):
        raise SystemExit(f"Unexpected Play feature graph for {' '.join(arguments)}: {sorted(found)}")


def check_locked_versions():
    expected = ("30.0.2", "registry+https://github.com/rust-lang/crates.io-index")
    root = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    release = root["workspace"]["package"]["version"]
    manifests = [Path("Cargo.toml"), *Path("crates").glob("nara_*/Cargo.toml")]
    manifests += [Path(path).with_name("Cargo.toml") for path in LOCKFILES[1:]]
    for manifest in sorted(set(manifests)):
        package = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]
        version = package["version"]
        if version not in (release, {"workspace": True}):
            raise SystemExit(f"{manifest} has version {version}, expected {release}")

    for path in LOCKFILES:
        with Path(path).open("rb") as locked:
            entries = tomllib.load(locked)["package"]
        for entry in entries:
            if re.match(r"^nara(?:[-_]|$)", entry["name"]) and "source" not in entry:
                if entry["version"] != release:
                    raise SystemExit(f"{path} has {entry['name']} {entry['version']}, expected {release}")
        wgpu = [entry for entry in entries if entry["name"] == "wgpu"]
        if len(wgpu) != 1:
            raise SystemExit(f"{path} resolves {len(wgpu)} wgpu package identities")
        found = wgpu[0]["version"], wgpu[0].get("source")
        if found != expected:
            raise SystemExit(f"{path} resolves an unexpected wgpu package: {found}")


def check_rust_sources():
    prohibited = re.compile(
        r"\bpub\s+mod\s+__private\b|\b__RuntimeDriverPort\b|"
        r"\b(?:std::)?process::abort\s*\(|\b(?:std::)?mem::forget\s*\("
    )
    files = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--",
         "src", "crates", "examples", "reference-game", "reference-game-3d", "tests", "tools"],
        encoding="utf-8",
    ).split("\0")
    for path in sorted(set(files)):
        if not path.endswith(".rs") or not Path(path).is_file():
            continue
        for number, line in enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1):
            if not line.lstrip().startswith("//") and prohibited.search(line):
                raise SystemExit(f"{path}:{number} uses a retired pattern: {line.strip()}")


def check_source_size():
    def rust_lines(directory):
        return sum(
            len(path.read_text(encoding="utf-8").splitlines())
            for path in directory.rglob("*.rs")
        )

    facade = rust_lines(Path("src"))
    if facade > 1_500:
        raise SystemExit(f"Root src has {facade:,} Rust lines; the limit is 1,500")
    for manifest in sorted(Path("crates").glob("*/Cargo.toml")):
        lines = rust_lines(manifest.parent / "src")
        if lines > 30_000:
            print(f"Warning: {manifest.parent.name}/src has {lines:,} Rust lines; review its scope")


def check_release_files():
    reference = Path("docs/design/editor-reference")
    documents = [Path(name) for name in ("README.md", "STRATEGY.md", "CHANGELOG.md")]
    documents += [path for path in Path("docs").rglob("*.md") if not path.is_relative_to(reference)]
    documents = [path for path in documents if path.is_file()]
    active = len(documents)
    if active > 25:
        raise SystemExit(f"The repository has {active} active documents; the limit is 25")
    local_path = re.compile(r"(?i)\b[a-z]:[\\/](?!/)|file://|/(?:Users|home)/")
    for document in documents:
        if local_path.search(document.read_text(encoding="utf-8")):
            raise SystemExit(f"{document} contains a machine-local link or path")
    for path in sorted(Path("docs/architecture/adr").glob("ADR-*.md")):
        lines = len(path.read_text(encoding="utf-8").splitlines())
        if lines > 150:
            raise SystemExit(f"{path} has {lines} lines; the ADR limit is 150")
    for name in ("LICENSE-APACHE", "LICENSE-MIT"):
        if not Path(name).is_file():
            raise SystemExit(f"The workspace is missing {name}")
    for starter in (
        Path("crates/nara_project/src/workflow/template/Cargo.toml.in"),
        Path("crates/nara_project/src/workflow/template_3d/Cargo.toml.in"),
    ):
        manifest = tomllib.loads(
            starter.read_text(encoding="utf-8").format_map(
                defaultdict(lambda: '"placeholder"'),
            )
        )
        if any(
            name == "wgpu" or (isinstance(source, dict) and source.get("package") == "wgpu")
            for registry in manifest.get("patch", {}).values()
            for name, source in registry.items()
        ):
            raise SystemExit(f"{starter} overrides the registry WGPU release")


def check_linux_audio():
    target = ("--target", "x86_64-unknown-linux-gnu", "--no-default-features")
    portable = packages("-p", "nara", *target, "--features", "audio-device")
    if not {"nara_audio", "cpal", "alsa"} <= portable:
        raise SystemExit("Linux audio-device must enable CPAL with ALSA")
    if any(name == "pipewire" or name.startswith("pipewire-") for name in portable):
        raise SystemExit("Linux audio-device must work without PipeWire")
    for profile in ("full-2d", "full-3d"):
        graph = packages("-p", "nara", *target, "--features", profile)
        if not {"nara_audio", "alsa", "pipewire"} <= graph:
            raise SystemExit(f"Linux {profile} must include PipeWire and its ALSA fallback")


if __name__ == "__main__":
    ui = r"(?:open[-_]gpui|gpui)(?:[-_]|$)"
    editor = rf"{ui}|nara[-_](?:editor|tooling)(?:[-_]|$)|dear[-_]imgui"
    model_parser = r"baozi(?:[-_]|$)|nara_import_baozi$"
    fret = r"fret(?:[-_]|$)"
    fret_host = r"fret[-_]host(?:[-_]|$)"
    shipping = re.compile(rf"{editor}|nara_project$|bevy_reflect$|{model_parser}|{fret_host}")
    export_assets = re.compile(rf"{shipping.pattern}|^(?:notify|png|ron|image|block_compression|serde_json|rerecast)$")
    native_devices = r"cpal|gilrs|objc2-core-haptics|objc2-game-controller|pipewire"
    check_dependencies(
        "nara", re.compile(rf"{export_assets.pattern}|{fret}|^(?:nara_render_.*|nara_nav|nara_window|nara_audio|nara_ui|wgpu|winit|{native_devices})$"),
        "--no-default-features", "--features", "headless",
    )
    for profile, other in (("2d", "3d"), ("3d", "2d")):
        opposite = rf"{export_assets.pattern}|^(?:nara_(?:render_|physics){other}|rapier{other})$"
        if profile == "2d":
            opposite += r"|^nara_nav$"
        desktop = rf"^(?:winit|nara_ui|nara_audio|nara_nav|{native_devices})$"
        check_dependencies(
            "nara", re.compile(rf"{opposite}|{desktop}|{fret}"),
            "--no-default-features", "--features", profile,
        )
        check_dependencies(
            "nara", re.compile(opposite), "--no-default-features", "--features", f"full-{profile}",
        )
        check_game_ui("nara", "--no-default-features", "--features", f"full-{profile}")
    navigation = packages("-p", "nara", "--no-default-features", "--features", "full-3d", edges="normal")
    if "nara_nav" not in navigation:
        raise SystemExit("full-3d must include cooked navigation")
    nav_presentation = rf"{fret}|^(?:wgpu|winit|nara_ui|nara_render_.*)$"
    check_dependencies("nara_nav", re.compile(nav_presentation), "--all-features")
    check_dependencies("nara_nav", re.compile(
        rf"{nav_presentation}|^(?:rerecast|polyanya|geo|rayon|ron|serde|nara_physics3d|zstd-sys)$"
    ))
    for profile in ("headless", "2d", "3d", "full-2d", "full-3d", "nav-3d"):
        check_dependencies(
            "nara", re.compile(r"^zstd-sys$"), "--target", "wasm32-unknown-unknown",
            "--no-default-features", "--features", profile,
        )
        check_play_features("-p", "nara", "--no-default-features", "--features", profile)
    shader_compiler = re.compile(r"^(?:wesl(?:-.*)?|wgsl-parse|wgsl-types)$")
    for profile in ("2d", "3d", "full-2d", "full-3d"):
        check_dependencies(
            "nara", shader_compiler, "--no-default-features", "--features", profile, edges="normal",
        )
    for game in ("reference-game", "reference-game-3d"):
        check_game_ui(f"nara-{game}", "--manifest-path", f"{game}/Cargo.toml",
                      "--no-default-features", "--features", "desktop")
        check_dependencies(
            f"nara-{game}", shader_compiler, "--manifest-path", f"{game}/Cargo.toml",
            "--no-default-features", "--features", "desktop", edges="normal",
        )
        check_play_features("--manifest-path", f"{game}/Cargo.toml", "--no-default-features",
                            "--features", "desktop")
        check_play_features("--manifest-path", f"{game}/Cargo.toml", "--no-default-features",
                            "--features", "editor-play", development=True)
    check_dependencies(
        "nara-shared-viewport", shader_compiler, "--manifest-path", "examples/shared-viewport/Cargo.toml",
        "--all-features", edges="normal",
    )
    check_dependencies(
        "nara", re.compile(rf"{shipping.pattern}|{shader_compiler.pattern}"),
        "--no-default-features", "--features", "desktop-winit,debug-hud,audio-device,gamepad", edges="normal",
    )
    check_dependencies("nara", re.compile(rf"{editor}|ctrlc$|{model_parser}|{fret_host}"), "--all-features")
    for features in ("desktop-winit,render-3d", "desktop-winit,render-wgpu"):
        check_dependencies(
            "nara", re.compile(r"^(nara_render_2d|nara_ui)$"),
            "--no-default-features", "--features", features,
        )
    check_dependencies(
        "nara", shipping,
        "--no-default-features", "--features",
        "physics-2d,audio-device,presentation-2d,presentation-ui,desktop-winit,render-wgpu",
    )
    check_dependencies(
        "nara", export_assets,
        "--no-default-features", "--features", "desktop-winit,render-3d,scene-cooked",
    )
    check_dependencies(
        "nara-reference-game", shipping, "--manifest-path", "reference-game/Cargo.toml",
        "--features", "desktop",
    )
    check_dependencies(
        "nara-reference-game", export_assets,
        "--manifest-path", "reference-game/Cargo.toml", "--no-default-features", "--features", "desktop",
    )
    check_dependencies(
        "nara-reference-game-3d", export_assets,
        "--manifest-path", "reference-game-3d/Cargo.toml", "--no-default-features", "--features", "desktop",
    )
    check_dependencies("nara_project", re.compile(rf"{editor}|^(?:wgpu|winit)$"), "--all-features")
    check_dependencies("nara_import_baozi", re.compile(rf"{editor}|^(?:wgpu|winit)$"))
    for renderer in ("nara_render_core", "nara_render_2d"):
        check_dependencies(renderer, re.compile(r"^nara_ui$"), "--all-features")
    check_dependencies("nara_render_3d", re.compile(r"^(nara_ui|nara_render_2d)$"), "--all-features")
    check_dependencies(
        "nara_editor_core",
        re.compile(rf"{editor}|(?:wgpu|winit|dockspace)(?:[-_]|$)"),
        "--all-features",
    )
    check_dependencies(
        "nara_editor_gizmo",
        re.compile(rf"{editor}|(?:winit|dockspace)(?:[-_]|$)"),
        "--all-features",
    )
    editor_packages = re.compile(editor)
    for manifest in sorted(Path("crates").glob("nara_*/Cargo.toml")):
        with manifest.open("rb") as stream:
            package = tomllib.load(stream)["package"]["name"]
        if not editor_packages.match(package) and package not in {"nara_project", "nara_import_baozi"}:
            check_dependencies(package, shipping, "--all-features")
    check_locked_versions()
    check_rust_sources()
    check_source_size()
    check_release_files()
    check_linux_audio()
    first_game = Path("examples/first_game.rs")
    lines = len(first_game.read_text(encoding="utf-8").splitlines())
    if lines > 100:
        raise SystemExit(f"{first_game} has {lines} lines; the first-game limit is 100")
    print("Dependency and source boundaries passed.")
