"""Check the v2 dependency boundaries and keep retired patterns out of new Rust code."""

from argparse import ArgumentParser
from collections import Counter, defaultdict
from graphlib import CycleError, TopologicalSorter
from pathlib import Path, PureWindowsPath
from functools import cache
import hashlib
import ast
import io
import json
import os
import re
import shlex
import subprocess
import tokenize
import tomllib


LOCKFILES = (
    "Cargo.lock",
    "reference-game/Cargo.lock",
    "reference-game-3d/Cargo.lock",
)
FRET_REVISION = "f9eb5aa54e171c4e3e78bf4888b13d2296f381a0"
FRET_SOURCE = f"git+https://github.com/fret-ui/fret?rev={FRET_REVISION}#{FRET_REVISION}"
WORKSPACE_ADR = Path("docs/architecture/adr/ADR-001-workspace-and-dependency-law.md")
SHIPPING_PROFILES = ("headless", "2d", "3d", "full-2d", "full-3d")
EDITOR_PACKAGE_PATTERN = (
    r"(?:open[-_]gpui|gpui)(?:[-_]|$)|nara[-_](?:editor|tooling)(?:[-_]|$)|dear[-_]imgui"
)
EDITOR_CRATES = (
    "nara_editor", "nara_editor_core", "nara_editor_viewport_wgpu",
)
UI_PACKAGE_PATTERN = r"^(?:dockspace|fret|egui|iced|slint|gtk4?|imgui)(?:[-_]|$)"
TOOLING_PACKAGES = (
    "nara_manifest", "nara_bake_lighting", "nara_cook", "nara_project", "nara_cli", "nara_capture_args", "nara_shot", "nara_dev_capture",
)
TOOLING_PATTERN = rf"^(?:{'|'.join(TOOLING_PACKAGES)})$"
# Match qualified SDK bindings as well as the bare package names in Cargo.lock.
UPSCALER_SDK = re.compile(
    r"(?i:^(?:(?:.*[-_])?(?:dlss|nvngx|metal[-_]?fx|fidelity[-_]?fx|xess|fsr[0-9]*[-_]?sys)"
    r"|(?:ffx|amd)[-_]fsr|nvidia[-_]ngx|nv[-_]streamline|streamline[-_]sys)(?:[0-9]+)?(?:[-_]|$)"
    r"|^streamline$)"
)
DEPENDENCY_BANS = re.compile(
    rf"{UPSCALER_SDK.pattern}|"
    rf"{EDITOR_PACKAGE_PATTERN}|{TOOLING_PATTERN}|bevy_reflect$|baozi(?:[-_]|$)|nara_import_baozi$"
    r"|fret[-_]host(?:[-_]|$)|dockspace(?:[-_]|$)"
    r"|prepose[-_](?:cook|baozi)(?:[-_]|$)|afterpose[-_]baozi(?:[-_]|$)"
)
DEV_SESSION_PACKAGES = {"nara_dev_runtime"}
FRET_SOURCE_BANS = r"^fret[-_](?:compiler|syntax)$"
ATLAS_TOOLS = r"^(?:tex-packer-core|tex-packer-layout|jagua-rs)$"
SPRITE_ANIM_BANS = re.compile(rf"{ATLAS_TOOLS}|^(?:wgpu|winit|nara_render_core|nara_render_2d|nara_render_3d|image)$")
SHIPPING_BANS = re.compile(rf"{DEPENDENCY_BANS.pattern}|{ATLAS_TOOLS}|{FRET_SOURCE_BANS}|^(?:nara_nav_bake|hodox-bake|hodox-oracle|rerecast|spade|nara_dev_protocol|nara_dev_runtime|krisix-cook|skera|write-fonts|woff2?(?:[-_].*)?)$")
ASSET_CRATES = ("nara_asset", "nara_asset_core", "nara_asset_npak", "nara_asset_formats", "nara_asset_authoring")
ASSET_CLASSIFICATION = Path("crates/nara_asset_core/src/classification.rs")
SHIPPING_ASSET_BANS = re.compile(
    rf"{SHIPPING_BANS.pattern}|^(?:nara_asset_authoring|notify|png|ron|image|zune-jpeg|image-webp|exr|block_compression|serde_json|rayon|rayon-core)$"
)
RUNTIME_WESL = re.compile(r"^(?:wesl(?:-.*)?|wgsl-parse|wgsl-types)$")
STOCK_WASM_SHADER_COMPILERS = re.compile(rf"^(?:naga|nara_shader_build)$|{RUNTIME_WESL.pattern}")
BARYX_2D = r"baryx-2d|baryx-geom2d"
BARYX_3D = r"baryx-3d|baryx-geom3d|baryx-vehicle|baryx-vhacd|baryx-ragdoll|baryx-softbody|afterpose-baryx"
BARYX_ANY = r"afterpose-baryx|baryx(?:[-_].*)?"
PHYSICS_3D_PACKAGES = rf"^(?:nara_physics3d|(?:rapier|parry)3d.*|{BARYX_3D}|rerecast)$"
RENDER_3D_EXTENSIONS = (
    "nara_post_process_3d", "nara_vfx_3d", "nara_gi_3d", "nara_sprite_3d",
)
RENDER_3D_EXTENSIONS_PATTERN = "|".join(RENDER_3D_EXTENSIONS)
STOCK_NET_BANS = re.compile(r"^(?:nara_net.*|reelback.*)$")
STOCK_SPINE_BANS = re.compile(r"^(?:nara_spine2d|spine2d(?:-.*)?)$")
SPINE_HOST_BANS = re.compile(
    r"^(?:wgpu(?:-.*)?|winit|ron|fret(?:-.*)?|dockspace(?:-.*)?|nara_editor.*|"
    r"nara_window|nara_render_2d|nara_render_3d|nara_render_core|nara_render_host|"
    r"nara_post_process.*|nara_ui|nara_audio|nara_net.*|reelback.*)$"
)
NET_BROWSER_ONLY = r"^(?:web-sys|nara_net_web|reelback-webtransport-web)$"
NET_HOST_PACKAGES = (
    r"^(?:wgpu(?:-.*)?|winit|fret(?:-.*)?|dockspace(?:-.*)?|nara_editor.*|"
    r"nara_window|nara_render_.*|nara_ui|nara_audio)$|" + NET_BROWSER_ONLY
)
NET_NATIVE_ONLY = r"^reelback-(?:driver-tokio|udp|ws|webtransport-native|webrtc|steam)$"
NET_RUNTIME_PACKAGES = r"^(?:tokio|tokio-tungstenite|wtransport|quinn|quinn-proto|quinn-udp|tungstenite|str0m)$"
NET_CORE = ("reelback", "reelback-core", "reelback-wire")
WASM_TARGET = ("--target", "wasm32-unknown-unknown")
TOOL_COMMAND_DOCS = (
    "README.md",
    "docs/guides/first-2d-game.md",
    "docs/guides/first-3d-game.md",
    "reference-game-3d/README.md",
    "docs/architecture/overview.md",
    "docs/architecture/adr/ADR-001-workspace-and-dependency-law.md",
    "docs/architecture/adr/ADR-003-shared-gpu-rendering-and-color.md",
    "docs/architecture/adr/ADR-006-project-workflow-and-supervised-play.md",
    "docs/architecture/adr/ADR-008-agent-tooling-and-verification-contract.md",
    "docs/architecture/baozi-and-fret-integration.md",
)


def packages(*arguments, edges="normal,build"):
    tree = subprocess.check_output(
        ["cargo", "tree", "--locked", "--color=never", "--edges", edges,
         "--prefix", "none", *arguments],
        text=True,
    )
    return {line.split()[0] for line in tree.splitlines() if line.strip()}


def check_dependency_bans(package, graph, forbidden, features, allowed=()):
    unexpected = sorted(name for name in graph if forbidden.match(name) and name not in allowed)
    if unexpected:
        raise SystemExit(f"{package} {' '.join(features)} includes forbidden packages: {', '.join(unexpected)}")


def check_dependencies(package, forbidden, *features, edges="normal,build", required=(), allowed=(),
                       allow_fret_png=False):
    graph = packages("-p", package, *features, edges=edges) - {package}
    if allow_fret_png and "png" in graph:
        allowed = (*allowed, *fret_bitmap_png(package, *features))
    check_dependency_bans(package, graph, forbidden, features, allowed)
    missing = sorted(set(required) - graph)
    if missing:
        raise SystemExit(f"{package} {' '.join(features)} is missing required packages: {', '.join(missing)}")


DEV_PROFILES = ("dev-2d", "dev-3d")


WAVE113_BANS = {
    "nara_input": r"fret[-_].*|nara_(?:ui|window|render_.*|audio|save|narrative|dev_.*)|wgpu|winit",
    "nara_window": r"nara_ui",
    "nara_audio": r"wgpu|winit|fret[-_].*|nara_net|nara_window",
    "nara_dev_runtime": r"wgpu|winit",
    "nara_cook": r"wgpu|winit|nara_dev_runtime",
}


def check_wave113_dependencies():
    for package, forbidden in WAVE113_BANS.items():
        check_dependencies(package, re.compile(rf"^(?:{forbidden})$"),
                           "--all-features", "--target", "all", edges="normal,build")


def check_core_dependency_boundaries():
    check_wave113_dependencies()
    no_app = re.compile(r"^nara_app$")
    for package in ("nara_reflect", "nara_asset", "nara_manifest", "nara_render_settings", "nara_dev_protocol"):
        check_dependencies(package, no_app, "--no-default-features", "--target", "all")
    check_dependencies(
        "nara_reflect", no_app, "--no-default-features", "--features", "serde,postcard", "--target", "all",
    )
    check_dependencies(
        "nara_asset", no_app, "--no-default-features", "--features", "reflect", "--target", "all",
    )
    all_configurations = ("--all-features", "--target", "all")
    check_dependencies(
        "nara_reflect", re.compile(r"^nara_asset(?:_|$)"), *all_configurations,
        edges="normal,build,dev",
    )
    for package in ASSET_CRATES:
        check_dependencies(package, re.compile(r"^(?:wgpu|winit)$"), *all_configurations)
    media = r"image|block_compression|notify"
    check_dependencies(
        "nara_asset_core", re.compile(rf"^(?:{media}|ron|lz4_flex|ruzstd|zstd|zstd-sys|nara_asset.*)$"),
        *all_configurations,
    )
    check_dependencies(
        "nara_asset_npak", re.compile(rf"^(?:{media}|ron|nara_asset(?:_formats|_authoring)?)$"),
        *all_configurations,
    )
    check_dependencies(
        "nara_asset_authoring", re.compile(rf"^(?:{media})$"),
        "--no-default-features", "--features", "authoring", "--target", "all",
    )
    check_dependencies("nara_asset_formats", re.compile(rf"^(?:{media}|ron)$"), "--target", "all")
    check_dependencies(
        "nara_asset", re.compile(r"^nara_asset_authoring$"), "--all-features", "--target", "wasm32-unknown-unknown",
    )
    check_dependencies("nara_scene", re.compile(r"^nara_(?:content|save)$"), *all_configurations)
    check_dependencies(
        "nara_physics", re.compile(rf"^(?:wgpu|winit|(?:rapier|parry).*|{BARYX_ANY}|rerecast)$"),
        *all_configurations,
    )
    check_dependencies(
        "nara_physics2d", re.compile(rf"^(?:wgpu|winit|spade|(?:rapier|parry)[23]d.*|{BARYX_ANY})$"),
        "--no-default-features", "--target", "all",
    )
    check_dependencies(
        "nara_physics3d", re.compile(rf"^(?:wgpu|winit|(?:rapier|parry)[23]d.*|{BARYX_ANY})$"),
        "--no-default-features", "--target", "all",
    )
    headless_tooling_bans = re.compile(rf"{EDITOR_PACKAGE_PATTERN}|^(?:wgpu|winit)$")
    check_dependencies("nara_dev_protocol", headless_tooling_bans, *all_configurations)
    for profile in SHIPPING_PROFILES:
        extra_opposite = (
            f"|nara_render_data_3d|{RENDER_3D_EXTENSIONS_PATTERN}"
            if profile in ("2d", "full-2d")
            else ""
        )
        check_dependencies(
            "nara", re.compile(rf"{SHIPPING_BANS.pattern}|^(?:tempfile|nara_asset_authoring|nara_dev_protocol{extra_opposite})$"),
            "--no-default-features", "--features", profile, "--target", "all",
        )


def check_physics_backend_isolation():
    for dimension, other, opposite in (("2d", "3d", BARYX_3D), ("3d", "2d", BARYX_2D)):
        package = f"nara_physics{dimension}"
        common = rf"^(?:wgpu|winit|(?:rapier|parry)[23]d.*|{opposite}|nara_physics{other}|nara_net)$"
        for target in ((), WASM_TARGET, ("--target", "all")):
            check_dependencies(
                package, re.compile(common + r"|^reelback(?:-[a-z0-9-]+)?$"),
                "--no-default-features", "--features", "baryx", *target,
                required=(f"baryx-{dimension}",),
            )
            check_dependencies(
                package, re.compile(common), "--no-default-features", "--features", "reelback", *target,
                required=(f"baryx-{dimension}", "reelback-baryx", "reelback-core"),
            )


def check_headless_editor_boundaries():
    headless = re.compile(
        rf"{EDITOR_PACKAGE_PATTERN}|{UI_PACKAGE_PATTERN}|^(?:wgpu|winit|nara_project)(?:[-_]|$)|^(?:(?:rapier|parry)[23]d.*|{BARYX_ANY})$"
    )
    all_configurations = ("--all-features", "--target", "all")
    check_dependencies(
        "nara_editor_core", headless, *all_configurations, edges="normal,build,dev",
        required=("nara_animation", "nara_sprite_anim", "dopesheet", "nara_dev_protocol"),
    )
    check_dependencies(
        "nara_editor_core", re.compile(r"^syn$"), *all_configurations, edges="no-proc-macro",
    )


def check_editor_viewport_wgpu_boundaries():
    host_bans = re.compile(rf"{EDITOR_PACKAGE_PATTERN}|{UI_PACKAGE_PATTERN}|^winit(?:[-_]|$)")
    preview_dependencies = ("nara_editor_core", "nara_editor_gizmo")
    check_dependencies(
        "nara_editor_viewport_wgpu", host_bans, "--all-features", "--target", "all",
        edges="normal,build,dev", required=(*preview_dependencies, "wgpu"),
        allowed=preview_dependencies,
    )
    check_dependencies(
        "nara_editor_viewport_wgpu", host_bans, "--no-default-features", "--target", "all",
        required=("wgpu",),
    )


def native_adapter_module(tokens):
    """Collect attributes attached to the module, skipping other item boundaries."""
    guard = ['cfg', '(', 'not', '(', 'target_family', '=', '"wasm"', ')', ')']
    declarations = [i for i in range(len(tokens)) if tokens[i:i + 2] == ['mod', 'external_upscaler']]
    if len(declarations) != 1:
        return False
    pos = declarations[0] - 1
    if pos < 0 or tokens[pos] != 'pub':
        return False
    while pos and tokens[pos - 1] == ']':
        depth = 1
        start = pos - 2
        while start >= 0 and depth:
            depth += (tokens[start] == ']') - (tokens[start] == '[')
            start -= 1
        if start < 0 or tokens[start] != '#':
            break
        if tokens[start + 2:pos - 1] == guard:
            return True
        pos = start
    return False


def check_adapter_signatures(files):
    """Follow local types reachable from the adapter API, ignoring method bodies."""
    definitions = {}
    roots = {'ExternalUpscalerBackend', 'NativeReconstructionDispatcher', 'ExternalUpscalerFrame',
             'ExternalUpscalerRegistry', 'UpscalerTexture', 'ReconstructionContext', 'ReconstructionPass'}
    for path in files:
        tokens = [t for t, _ in rust_tokens(path.read_text(encoding='utf-8'))]
        i = 0
        while i + 1 < len(tokens):
            kind, name = tokens[i:i + 2]
            if kind == 'as' and i:
                definitions.setdefault(name, set()).add(tokens[i - 1])
            if kind not in {'trait', 'impl', 'struct', 'enum', 'type', 'fn'}:
                i += 1
                continue
            j = i + 2
            while j < len(tokens) and tokens[j] not in {'{', ';'}:
                j += 1
            signature = tokens[i + 2:j]
            if kind == 'impl' and 'for' in signature:
                name = signature[signature.index('for') + 1]
            if tokens[j:j + 1] == ['{']:
                end = rust_group_end(tokens, j)
                if kind != 'fn':
                    k = j + 1
                    while k < end:
                        if tokens[k] == '{' and kind in {'trait', 'impl'}:
                            k = rust_group_end(tokens, k) + 1
                        else:
                            signature.append(tokens[k])
                            k += 1
                j = end
            if kind != 'fn':
                definitions.setdefault(name, set()).update(signature)
            i = j + 1
    forbidden = {'Queue', 'RenderPassContext', 'GpuContext', 'ImageProducerContext', 'SubmissionPassContext'}
    while roots:
        name = roots.pop()
        if name in forbidden:
            raise SystemExit(f"external_upscaler must not expose {name}")
        roots.update(definitions.pop(name, ()))


def check_temporal_boundaries(root=Path(".")):
    src = root / "crates/nara_post_process_3d/src"
    tokens = [token for token, _ in rust_tokens((src / 'lib.rs').read_text(encoding='utf-8'))]
    i = 0
    unconditional = False
    while tokens[i:i + 3] == ['#', '!', '[']:
        end = rust_group_end(tokens, i + 2)
        unconditional |= tokens[i + 3:end] == ['forbid', '(', 'unsafe_code', ')']
        i = end + 1
    if not unconditional:
        raise SystemExit("nara_post_process_3d requires unconditional #![forbid(unsafe_code)]")
    if not native_adapter_module(tokens):
        raise SystemExit("external_upscaler must be native-only")
    core = root / 'crates/nara_render_core/src/gpu'
    for directory in (src, core):
        files = sorted((directory / 'external_upscaler').rglob('*.rs'))
        adapter = directory / 'external_upscaler.rs'
        if adapter.exists() or not files:
            files.insert(0, adapter)
        if directory == core and (core / 'reconstruction.rs').exists():
            files.append(core / 'reconstruction.rs')
        check_adapter_signatures(files)
    if core.with_suffix('.rs').exists():
        core_tokens = [t for t, _ in rust_tokens(core.with_suffix('.rs').read_text(encoding='utf-8'))]
        if not native_adapter_module(core_tokens):
            raise SystemExit("core external_upscaler must be native-only")
    gpu = re.compile(r"^(?:wgpu(?:[-_].*)?|winit)$")
    for package in ("nara_render_frame", "nara_render_settings", "nara_render_data_3d"):
        check_dependencies(package, gpu, "--all-features", "--target", "all", edges="normal,build,dev")


def check_renderer_boundaries():
    for renderer, banned in (
        ("nara_render_shaders", "wgpu|winit|nara_render_core|nara_render_frame|nara_render_host|nara_post_process|nara_shader_build|nara_ui|nara_render_2d|nara_render_3d"),
        ("nara_render_frame", "wgpu|winit|nara_render_core|nara_render_host|nara_post_process|nara_ui|nara_render_2d|nara_render_3d|nara_post_process_3d|nara_vfx_3d|nara_gi_3d"),
        ("nara_render_core", "winit|nara_render_host|nara_post_process|nara_ui|nara_render_2d|nara_render_3d|nara_render_data_3d|nara_post_process_3d|nara_vfx_3d|nara_gi_3d"),
        ("nara_render_host", "nara_post_process|nara_ui|nara_render_2d|nara_render_3d|nara_post_process_3d|nara_vfx_3d|nara_gi_3d|nara_world_3d"),
        ("nara_post_process", "winit|nara_render_host|nara_render_2d|nara_render_3d|nara_post_process_3d|nara_gi_3d|nara_vfx_3d|nara_world_3d|nara_ui"),
        ("nara_render_2d", f"nara_render_host|nara_post_process|nara_ui|nara_render_3d|nara_render_data_3d|{RENDER_3D_EXTENSIONS_PATTERN}"),
        ("nara_render_3d", "nara_render_host|nara_ui|nara_render_2d|nara_vfx_3d|nara_gi_3d"),
        ("nara_gi_3d", "nara_render_host|nara_ui|nara_render_2d|nara_world_3d|nara_post_process_3d|nara_vfx_3d"),
        ("nara_post_process_3d", "nara_render_host|nara_ui|nara_render_2d"),
        ("nara_vfx_3d", "nara_render_host|nara_ui|nara_render_2d|nara_post_process_3d|nara_world_3d|winit"),
        ("nara_world_3d", "nara_render_host|nara_ui|nara_render_2d|winit"),
        ("nara_ui", "nara_render_host"),
    ):
        check_dependencies(renderer, re.compile(rf"^(?:{banned})$"), "--all-features", "--target", "all")
    check_dependencies(
        "nara_render_frame",
        re.compile(r"^(?:wgpu|winit|nara_render_core|nara_shader_build|nara_render_shaders)$"),
        "--no-default-features", "--features", "runtime,debug-draw,image,serde", "--target", "all",
    )
    # `image-import` pulls `nara_asset/image-import -> image -> png -> {flate2, crc32fast}`.
    check_dependencies(
        "nara_render_core",
        re.compile(r"^(?:winit|flate2|crc32fast|nara_render_host|nara_post_process)$"),
        "--no-default-features", "--features", "wgpu,wasm-retire,debug-draw,render-diagnostics,image-runtime,serde",
        "--target", "all",
    )
    for profile in ("full-3d", "dev-3d", "3d,gi-3d"):
        check_dependencies(
            "nara", DEPENDENCY_BANS if profile in DEV_PROFILES else SHIPPING_BANS,
            "--no-default-features", "--features", profile, edges="normal", required=("nara_gi_3d",),
        )


def check_render_core_host_isolation(
    core=Path("crates/nara_render_core"),
    post_process=Path("crates/nara_post_process"),
):
    manifest = tomllib.loads((core / "Cargo.toml").read_text(encoding="utf-8"))
    direct_bans = {
        "winit", "js-sys", "wasm-bindgen", "flate2", "crc32fast",
        "bevy_platform", "nara_render_host", "nara_post_process",
    }
    tables = [manifest.get("dependencies", {})]
    tables.extend(target.get("dependencies", {}) for target in manifest.get("target", {}).values())
    found = sorted({dep for table in tables for dep in table if dep in direct_bans})
    if found:
        raise SystemExit(
            f"nara_render_core/Cargo.toml declares forbidden host dependencies: {', '.join(found)}"
        )
    dev_tables = [manifest.get("dev-dependencies", {})]
    dev_tables.extend(target.get("dev-dependencies", {}) for target in manifest.get("target", {}).values())
    for forbidden_dev in ("nara_render_host", "nara_post_process", "nara_render_3d", "nara_post_process_3d"):
        if any(forbidden_dev in table for table in dev_tables):
            raise SystemExit(
                f"nara_render_core/Cargo.toml must not depend on {forbidden_dev} in dev-dependencies"
            )
    check_dependencies(
        "nara_render_core", re.compile(r"^(?:nara_render_host|nara_post_process|nara_render_3d|nara_post_process_3d)$"),
        "--all-features", "--target", "all", edges="normal,build,dev",
    )
    post_manifest = tomllib.loads((post_process / "Cargo.toml").read_text(encoding="utf-8"))
    if "nara_render_shaders" not in post_manifest.get("dependencies", {}):
        raise SystemExit(
            "nara_post_process/Cargo.toml must declare nara_render_shaders as a direct normal dependency"
        )


def check_webgpu_binding_budgets():
    subprocess.run([
        "cargo", "test", "--locked", "--lib",
        "-p", "nara_pbr_shader", "-p", "nara_render_3d",
        "-p", "nara_world_3d", "-p", "nara_gi_3d", "-p", "nara_sprite_3d",
        "-p", "nara_vfx_3d", "-p", "nara_post_process_3d", "-p", "nara_render_2d",
        "--features",
        "nara_render_3d/wgpu,nara_world_3d/render,nara_sprite_3d/wgpu,nara_vfx_3d/wgpu,nara_render_2d/wgpu,nara_render_2d/sprite-render",
        "webgpu_core_",
    ], check=True)


def check_network_boundaries():
    configurations = (
        ((), (), r"|^(?:nara_input|nara_physics.*)$"),
        (("--features", "rooms"), (), r"|^(?:nara_input|nara_physics.*)$"),
        (("--features", "ecs"), ("nara_ecs",), r"|^nara_physics.*$"),
        (("--features", "rollback"), ("nara_app", "nara_input"), r"|^nara_physics.*$"),
        (("--features", "rollback,physics-2d"), ("nara_app", "nara_input", "nara_physics2d"),
         rf"|^(?:nara_physics3d|rapier3d|parry3d|{BARYX_3D})$"),
        (("--features", "rollback,physics-3d"), ("nara_app", "nara_input", "nara_physics3d"),
         rf"|^(?:nara_physics2d|rapier2d|parry2d|{BARYX_2D})$"),
    )
    facade_configurations = (
        ("net", {"rooms"}, {"nara_core", "nara_reflect"}),
        ("net-rollback", {"rooms", "ecs", "rollback"}, {"nara_app", "nara_input"}),
        ("headless,net", {"rooms"}, {"nara_core", "nara_reflect"}),
        ("net-ecs", {"rooms", "ecs"}, {"nara_ecs"}),
        ("headless,net-ecs", {"rooms", "ecs"}, {"nara_ecs"}),
        ("headless,net,net-rollback", {"rooms", "ecs", "rollback"}, {"nara_app", "nara_input"}),
        ("physics-2d,net", {"rooms", "physics-2d"}, {"nara_physics2d"}),
        ("physics-3d,net", {"rooms", "physics-3d"}, {"nara_physics3d"}),
        ("physics-2d,net-rollback", {"rooms", "ecs", "rollback", "physics-2d"}, {"nara_physics2d"}),
        ("physics-3d,net-rollback", {"rooms", "ecs", "rollback", "physics-3d"}, {"nara_physics3d"}),
    )
    # The target union catches platform-specific leaks but cannot prove driver isolation.
    for target in ((), WASM_TARGET, ("--target", "all")):
        for features, required, extra_bans in configurations:
            bans = f"{NET_HOST_PACKAGES}|{NET_NATIVE_ONLY}{extra_bans}"
            if not features or "rooms" in features:
                # Dev fixtures pull in ECS platform runtimes on the target union.
                check_dependencies(
                    "nara_net", re.compile(NET_RUNTIME_PACKAGES),
                    "--no-default-features", *features, *target,
                    required=NET_CORE if features else (),
                )
            check_dependencies(
                "nara_net", re.compile(bans), "--no-default-features", *features, *target,
                edges="normal,build,dev", required=required + (NET_CORE if features else ()),
            )
        wasm = target == WASM_TARGET
        all_feature_bans = NET_HOST_PACKAGES + (f"|{NET_NATIVE_ONLY}|{NET_RUNTIME_PACKAGES}" if wasm else "")
        check_dependencies(
            "nara_net", re.compile(all_feature_bans),
            "--all-features", *target, edges="normal,build,dev",
            required=(*NET_CORE, "nara_physics2d", "nara_physics3d", "reelback-trace", "reelback-relay",
                      "reelback-simnet", "reelback-baryx",
                      *(() if wasm else ("reelback-driver-tokio", "reelback-udp", "reelback-ws", "reelback-webtransport-native"))),
        )
        if "all" not in target:
            ws_bans = NET_HOST_PACKAGES + (
                f"|{NET_NATIVE_ONLY}|{NET_RUNTIME_PACKAGES}"
                if wasm
                else r"|^reelback-(?:udp|webtransport-native|webrtc|steam)$|^(?:wtransport|quinn|quinn-proto|quinn-udp)$"
            )
            check_dependencies(
                "nara_net", re.compile(ws_bans),
                "--no-default-features", "--features", "ws", *target,
                required=(*NET_CORE, *(() if wasm else ("reelback-ws", "reelback-driver-tokio", "tokio", "tokio-tungstenite", "rustls", "webpki-roots"))),
            )
            if not wasm:
                features = resolved_features("-p", "nara_net", "--no-default-features", "--features", "ws", *target)
                if "webpki-roots" not in features.get("reelback-ws", ()):
                    raise SystemExit("native nara_net/ws requires reelback-ws/webpki-roots")
            wt_bans = NET_HOST_PACKAGES + (
                f"|{NET_NATIVE_ONLY}|{NET_RUNTIME_PACKAGES}"
                if wasm
                else r"|^reelback-(?:udp|ws|webrtc|steam)$|^(?:tokio-tungstenite|tungstenite)$"
            )
            check_dependencies(
                "nara_net", re.compile(wt_bans),
                "--no-default-features", "--features", "webtransport", *target,
                required=(*NET_CORE, *(() if wasm else ("reelback-webtransport-native", "reelback-driver-tokio", "tokio", "wtransport", "quinn"))),
            )
            web_bans = (
                f"{NET_NATIVE_ONLY}|{NET_RUNTIME_PACKAGES}"
                if wasm
                else f"{NET_BROWSER_ONLY}|{NET_NATIVE_ONLY}|{NET_RUNTIME_PACKAGES}"
            )
            check_dependencies(
                "nara_net_web", re.compile(web_bans), *target,
                required=("nara_net", *NET_CORE, *(("reelback-webtransport-web", "web-sys") if wasm else ())),
            )
        for selection, expected, required in facade_configurations:
            options = ("--no-default-features", "--features", selection, *target)
            graph = resolved_features("-p", "nara", *options)
            check_dependency_bans("nara", graph, re.compile(NET_HOST_PACKAGES), options)
            missing = sorted((required | {"nara_net", *NET_CORE}) - graph.keys())
            if missing:
                raise SystemExit(f"nara {selection} is missing required packages: {', '.join(missing)}")
            actual = graph["nara_net"]
            if actual != expected:
                raise SystemExit(
                    f"nara {selection} on {target} enables nara_net features {sorted(actual)}, "
                    f"expected {sorted(expected)}"
                )

    for target in ((), WASM_TARGET, ("--target", "all")):
        profiles = ("default", "headless") if "all" in target else ("default", *SHIPPING_PROFILES)
        for profile in profiles:
            flags = () if profile == "default" else ("--no-default-features", "--features", profile)
            bans = f"{STOCK_NET_BANS.pattern}|{STOCK_SPINE_BANS.pattern}"
            if profile == "headless":
                bans += f"|{NET_HOST_PACKAGES}"
            check_dependencies("nara", re.compile(bans), *flags, *target)
        if "all" in target:
            continue
        # Full profiles legitimately use the renderer, and IndexedDB on browser Wasm.
        for profile in ("full-2d", "full-3d"):
            check_dependencies(
                "nara", re.compile(NET_NATIVE_ONLY if target == WASM_TARGET else NET_BROWSER_ONLY),
                "--no-default-features", "--features", f"{profile},net-rollback", *target,
                required=("nara_net", *NET_CORE),
            )
            browser_bans = (
                f"{NET_NATIVE_ONLY}|{NET_RUNTIME_PACKAGES}"
                if target == WASM_TARGET
                else f"{NET_BROWSER_ONLY}|{NET_NATIVE_ONLY}"
            )
            check_dependencies(
                "nara", re.compile(browser_bans),
                "--no-default-features", "--features", f"{profile},net-browser", *target,
                required=(
                    "nara_net", *NET_CORE,
                    *(("nara_net_web", "reelback-webtransport-web", "web-sys") if target == WASM_TARGET else ()),
                ),
            )


def check_spine2d_boundaries(root=Path(".")):
    for crate_name in ("nara_spine2d", "nara_net_web"):
        source = (root / "crates" / crate_name / "src/lib.rs").read_text(encoding="utf-8")
        tokens = [token for token, _ in rust_tokens(source)]
        if tokens[:8] != ["#", "!", "[", "forbid", "(", "unsafe_code", ")", "]"]:
            raise SystemExit(f"{crate_name} requires unconditional #![forbid(unsafe_code)]")
    for target in ((), WASM_TARGET):
        for features in ("", "json", "binary", "json,binary"):
            flags = ("--features", features) if features else ()
            check_dependencies(
                "nara_spine2d", SPINE_HOST_BANS,
                "--no-default-features", *flags, *target,
                required=("spine2d", "nara_render_data", "nara_app", "nara_ecs"),
            )


def check_vfx_3d_runtime():
    renderer = r"^(?:wgpu|winit|nara_pbr_shader|nara_render_core|nara_render_3d|nara_shader_build)$"
    check_dependencies(
        "nara_vfx_3d", re.compile(rf"{renderer}|{RUNTIME_WESL.pattern}"),
        "--no-default-features", "--features", "runtime", "--target", "all",
        required=("nara_app", "nara_render_data", "nara_render_data_3d", "nara_scene"),
    )


def check_sprite_3d_boundaries():
    renderer = r"^(?:wgpu|winit|nara_pbr_shader|nara_render_core|nara_render_3d|nara_shader_build)$"
    physics_backends = rf"nara_physics[23]d|(?:rapier|parry)[23]d.*|{BARYX_ANY}"
    forbidden_sim = rf"{renderer}|{RUNTIME_WESL.pattern}|{EDITOR_PACKAGE_PATTERN}|^(?:{physics_backends}|nara_input|nara_camera_rig|nara_picking|nara_asset_authoring)$"
    check_dependencies(
        "nara_sprite_3d", re.compile(forbidden_sim),
        "--no-default-features", "--features", "runtime", "--target", "all",
        required=("nara_app", "nara_render_data", "nara_render_data_3d", "nara_scene", "nara_sprite_anim"),
    )
    forbidden_gpu = rf"{EDITOR_PACKAGE_PATTERN}|^(?:winit|{physics_backends}|nara_input|nara_camera_rig|nara_picking|nara_asset_authoring)$"
    check_dependencies(
        "nara_sprite_3d", re.compile(forbidden_gpu),
        "--no-default-features", "--features", "wgpu", "--target", "all",
        required=("nara_render_3d", "nara_pbr_shader", "nara_sprite_anim"),
    )


def check_gridmap_3d_boundaries():
    renderer = r"^(?:wgpu|winit|nara_pbr_shader|nara_render_core|nara_render_3d|nara_shader_build)$"
    physics_backends = rf"nara_physics[23]d|(?:rapier|parry)[23]d.*|{BARYX_ANY}"
    forbidden = rf"{renderer}|{RUNTIME_WESL.pattern}|{EDITOR_PACKAGE_PATTERN}|^(?:{physics_backends}|nara_input|nara_camera_rig|nara_picking|nara_asset_authoring|rayon|rayon-core)$"
    check_dependencies(
        "nara_gridmap_3d", re.compile(forbidden),
        "--no-default-features", "--features", "runtime", "--target", "all",
        required=("nara_app", "nara_geometry_gen", "nara_scene"),
    )


def check_gridmap_3d_bridge_boundaries():
    bridge = "nara_gridmap_3d_bridge"
    common = r"wgpu|winit|nara_render_3d|nara_nav_bake|rerecast|spade|hodox-grid"
    for features, banned, required in (
        ("render", "nara_physics3d|nara_nav", ("nara_render_data", "nara_render_data_3d")),
        ("physics,nara_physics3d/baryx", "rapier3d|nara_nav", ("nara_physics3d", "baryx-3d")),
        ("nav", "nara_physics3d", ("nara_nav",)),
    ):
        check_dependencies(
            bridge, re.compile(rf"^(?:{common}|{banned})$"),
            "--no-default-features", "--features", features, "--target", "all",
            required=("nara_gridmap_3d", *required),
        )
    check_dependencies(
        "nara", re.compile(r"^(?:nara_physics3d|nara_nav)$"),
        "--no-default-features", "--features", "gridmap-3d", "--target", "all",
        required=(bridge,),
    )
    for package, profile in (("nara", "2d"), ("nara", "full-2d"), ("nara", "headless"), ("nara_cook", "2d")):
        check_dependencies(package, re.compile(rf"^{bridge}$"), "--no-default-features",
                           "--features", profile, "--target", "all")


def check_tooling_boundaries():
    all_configurations = ("--all-features", "--target", "all")
    headless = re.compile(rf"{EDITOR_PACKAGE_PATTERN}|^(?:wgpu|winit)$")
    for package in ("nara_bake_lighting", "nara_nav_bake", "nara_cook", "nara_project", "nara_cli", *sorted(DEV_SESSION_PACKAGES)):
        check_dependencies(package, headless, *all_configurations)
    check_dependencies(
        "nara_manifest",
        re.compile(rf"^(?:wgpu|winit|rapier.*|{BARYX_ANY}|rerecast|nara_audio)$"),
        *all_configurations,
    )
    for profile in ("schema-2d", "schema-3d"):
        options = ("--no-default-features", "--features", profile, "--target", "all")
        graph = resolved_features("-p", "nara_cook", *options)
        extra = "|nara_render_data_3d" if profile == "schema-2d" else ""
        check_dependency_bans("nara_cook", graph, re.compile(
            rf"^(?:nara_render_[23]d|nara_window|nara_input|wgpu|winit|(?:rapier|parry)[23]d.*|{BARYX_ANY}{extra})$"), options)
        if "runtime" in graph.get("nara_render_frame", ()):
            raise SystemExit(f"nara_cook {profile} enables nara_render_frame/runtime")
    check_dependencies(
        "nara_cook",
        re.compile(rf"{PHYSICS_3D_PACKAGES}|^(?:wgpu|winit|nara_bake_lighting|nara_pbr_shader|"
                   rf"nara_render_3d|nara_render_data_3d|nara_window|nara_input|(?:rapier|parry)2d.*|{BARYX_2D})$"),
        "--no-default-features", "--features", "2d", "--target", "all",
        required=("nara_nav", "nara_nav_bake", "nara_physics2d", "nara_render_2d"),
    )
    check_dependencies(
        "nara_cook",
        re.compile(rf"^(?:(?:rapier|parry)[23]d.*|{BARYX_ANY})$"),
        "--no-default-features", "--features", "2d", "--target", "all",
        edges="normal,build,dev",
    )
    check_dependencies(
        "nara_cook", re.compile(r"^(?:wgpu|winit|nara_render_[23]d|nara_window|nara_input)$"),
        "--no-default-features", "--features", "3d", "--target", "all",
        required=("nara_nav", "nara_nav_bake", "nara_physics3d"),
    )


NATIVE_DEVICES = r"cpal|gilrs|objc2-core-haptics|objc2-game-controller|pipewire"
STOCK_AI_BANS = re.compile(r"^(?:nara_ai$|krisix)")


def shipping_profile_bans(target):
    fret = r"fret(?:[-_]|$)"
    wasm = ("--target", "wasm32-unknown-unknown")
    profile_bans = {
        "headless": rf"{SHIPPING_ASSET_BANS.pattern}|{fret}|^(?:nara_render_.*|nara_post_process|nara_post_process_3d|nara_world_3d|nara_gridmap_3d|nara_gridmap_3d_bridge|nara_sprite_3d|nara_vfx_3d|nara_gi_3d|nara_nav|nara_window|nara_input|nara_audio|nara_ui|rapier2d|rapier3d|{BARYX_ANY}|wgpu|winit|{NATIVE_DEVICES})$",
        "nav-2d": SHIPPING_BANS.pattern,
        "nav-3d": SHIPPING_BANS.pattern,
    }
    for profile, other in (("2d", "3d"), ("3d", "2d")):
        extra_opposite = f"|{FLAT_PROFILE_BANS}" if other == "3d" else ""
        baryx_other = BARYX_3D if other == "3d" else BARYX_2D
        opposite = rf"{SHIPPING_ASSET_BANS.pattern}|^(?:nara_(?:render_|physics){other}|rapier{other}|{baryx_other}{extra_opposite})$"
        desktop = rf"^(?:winit|nara_ui|nara_audio|nara_nav|{NATIVE_DEVICES})$"
        profile_bans[profile] = rf"{opposite}|{desktop}|{fret}"
        profile_bans[f"full-{profile}"] = opposite
    for profile, forbidden in profile_bans.items():
        if target == wasm:
            forbidden += r"|^zstd-sys$"
        elif profile in ("full-2d", "full-3d"):
            forbidden += r"|^web-sys$"
        if profile in ("2d", "3d", "full-3d", "nav-3d"):
            forbidden += r"|^hodox-grid$"
        profile_bans[profile] = forbidden
    return profile_bans


def check_ai_boundaries():
    runtime = ("krisix", "krisix-spatial", "krisix-htn", "krisix-crowd")
    headless = re.compile(
        rf"{SHIPPING_BANS.pattern}|^(?:wgpu|winit|fret)(?:[-_]|$)"
        r"|^(?:nara_window|nara_render_core|nara_render_host|nara_asset_authoring|nara_nav|ron|notify)$"
    )
    for target in ((), ("--target", "wasm32-unknown-unknown")):
        for profile in ("default", *SHIPPING_PROFILES):
            flags = () if profile == "default" else ("--no-default-features", "--features", profile)
            check_dependencies("nara", STOCK_AI_BANS, *target, *flags)
        check_dependencies(
            "nara_ai", headless, *target, "--no-default-features", "--features",
            "runtime,cooked,spatial,htn,crowd", required=runtime,
        )
        bans = shipping_profile_bans(target)
        for profile in ("full-2d", "full-3d"):
            options = (*target, "--no-default-features", "--features", f"{profile},ai-spatial,ai-htn,ai-crowd")
            check_dependencies("nara", re.compile(bans[profile]), *options,
                               required=("nara_ai", *runtime), allow_fret_png=True)
            dimension = profile.removeprefix("full-")
            check_dependencies(
                "nara", re.compile(bans[profile]), *target, "--no-default-features",
                "--features", f"{profile},ai-nav-{dimension}",
                required=("nara_ai", "nara_nav", "hodox", "krisix-spatial"), allow_fret_png=True,
            )


def check_navigation_boundaries():
    presentation = r"fret(?:[-_]|$)|^(?:wgpu|winit|nara_ui|nara_render_.*)$"
    runtime_bans = (
        rf"^(?:nara_nav_bake|hodox-bake|hodox-oracle|rerecast|spade|polyanya|geo|rayon|ron|serde|nara_physics[23]d|(?:rapier|parry)[23]d.*|{BARYX_ANY}|zstd-sys)$"
    )
    # The optional developer overlay shares the CPU drawing queues with other domains.
    check_dependencies("nara_nav", re.compile(rf"{presentation}|{runtime_bans}"),
                       "--all-features", "--target", "all", allowed=("nara_render_frame",))
    opposite_2d = rf"^(?:nara_physics2d|(?:rapier|parry)2d.*|{BARYX_2D}|spade)$"
    physics_3d = rf"^(?:nara_physics3d|(?:rapier|parry)3d.*|{BARYX_3D})$"
    for package, profile, dimension, banned, required in (
        ("nara_nav", "2d", "2d", runtime_bans, ()),
        ("nara_nav", "3d", "3d", runtime_bans, ()),
        ("nara_nav_bake", "2d", "2d", PHYSICS_3D_PACKAGES, ("spade",)),
        ("nara_nav_bake", "3d", "3d", rf"{opposite_2d}|{physics_3d}", ("rerecast",)),
        ("nara_nav_bake", "physics-3d", "3d", opposite_2d, ("rerecast", "nara_physics3d")),
    ):
        options = ("--no-default-features", "--features", profile, "--target", "all")
        graph = resolved_features("-p", package, *options)
        expected_grid = set() if dimension == "2d" else None
        if graph.get("hodox-grid") != expected_grid:
            raise SystemExit(f"{package} {profile} resolves hodox-grid {graph.get('hodox-grid')}, expected {expected_grid}")
        for dependency in ("nara_nav", "hodox", "hodox-cook"):
            actual = graph.get(dependency, set())
            if actual != {dimension}:
                raise SystemExit(f"{package} {profile} resolves {dependency} features {sorted(actual)}, expected {dimension}")
        check_dependency_bans(package, graph, re.compile(rf"{presentation}|{banned}"), options)
        missing = sorted(set(required) - graph.keys())
        if missing:
            raise SystemExit(f"{package} {profile} is missing required packages: {', '.join(missing)}")


def check_shipping_profile_features(features):
    for profile in ("default", *SHIPPING_PROFILES):
        pending = [profile]
        visited = set()
        while pending:
            feature = pending.pop()
            if feature in (*DEV_PROFILES, "dev-agent", "supervised-play", "dep:nara_dev_runtime"):
                raise SystemExit(f"Shipping profile {profile} enables {feature}")
            if feature not in visited:
                visited.add(feature)
                pending.extend(features.get(feature, ()))


def check_dev_profile(profile, required, extra_bans=""):
    options = ("--no-default-features", "--features", profile)
    bans = re.compile(rf"{DEPENDENCY_BANS.pattern}|{extra_bans}") if extra_bans else DEPENDENCY_BANS
    check_dependencies("nara", bans, *options, "--target", "all")
    # Stock shaders already pull in WESL through build dependencies.
    runtime = resolved_features("-p", "nara", *options, edges="normal")
    missing = sorted(required.keys() - runtime.keys())
    if missing:
        raise SystemExit(f"nara {profile} is missing runtime packages: {', '.join(missing)}")
    missing = sorted(
        f"{name}/{feature}"
        for name, features in required.items()
        for feature in features - runtime[name]
    )
    if missing:
        raise SystemExit(f"nara {profile} is missing runtime features: {', '.join(missing)}")


def check_dev_2d():
    with Path("Cargo.toml").open("rb") as manifest:
        check_shipping_profile_features(tomllib.load(manifest)["features"])
    check_dev_profile("dev-2d", {
        "nara_render_2d": {"sprite-render"},
        "nara_physics2d": set(),
        "nara_nav": {"2d"},
        "nara_nav_bake": {"2d"},
        "nara_audio": {"device"},
        "nara_input": {"gamepad", "replay"},
        "nara_scene": {"runtime"},
        "nara_save": set(),
        "nara_asset": {"image-import"},
        "nara_ui": {"debug-hud", "fret-source"},
        "nara_render_core": {"gpu-timestamps", "debug-draw"},
        "nara_window": {"winit"},
        "wesl": set(),
    }, extra_bans=r"^nara_render_data_3d$")


def check_dev_3d():
    with Path("Cargo.toml").open("rb") as manifest:
        check_shipping_profile_features(tomllib.load(manifest)["features"])
    check_dev_profile("dev-3d", {
        "nara_world_3d": set(),
        "nara_vfx_3d": {"runtime", "wgpu"},
        "nara_physics3d": set(),
        "nara_nav": {"3d"},
        "nara_nav_bake": {"3d", "physics-3d"},
        "nara_audio": {"device"},
        "nara_input": {"gamepad", "replay"},
        "nara_scene": {"runtime"},
        "nara_save": set(),
        "nara_asset": {"image-import"},
        "nara_ui": {"debug-hud", "fret-source"},
        "nara_render_core": {"gpu-timestamps", "debug-draw"},
        "nara_window": {"winit"},
        "wesl": set(),
    })


def check_game_ui(package, *features):
    expected = {f"fret-{crate}" for crate in ("base", "core", "data", "render", "wgpu")}
    graph = packages("-p", package, *features, edges="normal")
    missing = sorted(expected - graph)
    if missing:
        raise SystemExit(f"{package} is missing hostless UI packages: {', '.join(missing)}")
    check_dependencies(
        package,
        re.compile(rf"^(?:fret-(?:host|widgets|ui-assets)|dockspace)(?:[-_]|$)|^serde_json$|{FRET_SOURCE_BANS}"),
        *features,
    )
    return graph


def check_fret_authoring():
    check_dependencies(
        "nara_ui", re.compile(r"^(?:wgpu|winit)$"),
        "--no-default-features", "--features", "fret-authoring", "--target", "all",
    )


def check_ui_inspect_and_capture_boundaries():
    check_dependencies(
        "nara_ui", re.compile(r"^(?:wgpu|winit|fret-wgpu|fret-host|nara_render_host|nara_dev_capture)$"),
        "--no-default-features", "--features", "ui-inspect", "--target", "all",
        required=("fret-devtools", "nara_dev_protocol"),
    )
    check_dependencies(
        "nara_dev_capture",
        re.compile(rf"{EDITOR_PACKAGE_PATTERN}|^(?:nara|winit|fret-host|dockspace|nara_project|nara_cli)$"),
        "--all-features", "--target", "all",
    )


def check_fret_adr(path=WORKSPACE_ADR):
    contract = path.read_text(encoding="utf-8")
    if not re.search(rf"(?<![0-9a-fA-F]){FRET_REVISION}(?![0-9a-fA-F])", contract):
        raise SystemExit(f"{path} must reference the active Fret revision {FRET_REVISION}")


def check_headless_physics_2d():
    profile = ("--no-default-features", "--features", "headless,physics-2d", "--target", "all")
    check_dependencies(
        "nara", re.compile(r"^(?:wgpu|winit|nara_render_2d|nara_render_host|nara_post_process|nara_window|nara_input)$"),
        *profile, required=("nara_physics2d",),
    )
    # Include dev edges here too. Test-only authoring dependencies can unify cooked features.
    check_dependencies(
        "nara", re.compile(r"^(?:nara_asset_npak|ruzstd|zstd(?:-safe|-sys)?)$"),
        *profile, edges="normal,build,dev",
    )


def check_headless_3d_simulation():
    presentation = re.compile(
        r"^(?:wgpu|winit|nara_pbr_shader|nara_render_3d|nara_render_core|nara_render_host|nara_post_process|nara_render_2d|nara_window|nara_input)$"
    )
    for profile, required in (
        ("headless,physics-3d", ("nara_physics3d",)),
        ("headless,ragdoll,world-3d-sim", ("nara_physics3d", "nara_animation", "nara_world_3d")),
    ):
        check_dependencies(
            "nara", presentation, "--no-default-features", "--features", profile, "--target", "all",
            required=required,
        )
    check_dependencies(
        "nara_world_3d", presentation, "--no-default-features", "--features", "physics", "--target", "all",
    )


def check_camera_and_picking_boundaries():
    check_dependencies("nara_render_frame", re.compile(r"^(?:nara_window|wgpu|winit)$"),
                       "--no-default-features", "--features", "camera-data", "--target", "all")
    no_renderer_backend = re.compile(r"^(?:wgpu|winit|nara_pbr_shader)$")
    for dimension in ("2d", "3d"):
        extra = "|nara_render_data_3d" if dimension == "2d" else ""
        check_dependencies(
            "nara_camera_rig",
            re.compile(rf"^(?:nara_render_(?:[23]d|frame)|nara_window|nara_input|nara_app|nara_audio|nara_pbr_shader|wgpu|winit{extra})$"),
            "--no-default-features", "--features", f"schema-{dimension}", "--target", "all",
        )
        check_dependencies(
            "nara", no_renderer_backend,
            "--no-default-features", "--features", f"headless,camera-rig-{dimension},picking-{dimension}",
            "--target", "all", required=("nara_camera_rig", "nara_picking", f"nara_render_{dimension}", "nara_input"),
        )
    check_dependencies(
        "nara_camera_rig", re.compile(r"^(?:nara_render_data_3d|wgpu|winit|nara_audio|nara_pbr_shader)$"),
        "--no-default-features", "--features", "2d", "--target", "all",
    )
    check_dependencies(
        "nara_picking", re.compile(r"^(?:nara_render_data_3d|wgpu|winit|nara_pbr_shader)$"),
        "--no-default-features", "--features", "2d", "--target", "all",
    )
    check_dependencies("nara_camera_rig", re.compile(r"^nara_audio$"), "--all-features", "--target", "all")
    for package in ("nara_camera_rig", "nara_picking"):
        check_dependencies(package, no_renderer_backend, "--all-features", "--target", "all", edges="normal,build,dev")
    check_dependencies(
        "nara_render_3d", no_renderer_backend,
        "--no-default-features", "--features", "runtime", "--target", "all",
    )


def check_pbr_ownership(
    core=Path("crates/nara_render_core"),
    shaders=Path("crates/nara_render_shaders/shaders"),
):
    features = tomllib.loads((core / "Cargo.toml").read_text(encoding="utf-8"))["features"]
    retired = {"material-3d", "scene-3d", "winit"} & features.keys()
    if retired:
        raise SystemExit(f"nara_render_core declares retired features: {', '.join(sorted(retired))}")
    for shader in sorted(shaders.rglob("*.wesl")):
        parts = shader.relative_to(shaders).parts
        if any(part.lower().startswith("pbr") for part in parts):
            raise SystemExit(f"{shader} belongs in nara_pbr_shader")
    check_dependencies(
        "nara_render_core", re.compile(r"^nara_(?:pbr_shader|render_3d|render_data|render_data_3d|scene)$"),
        "--all-features", "--target", "all",
    )
    check_dependencies(
        "nara_pbr_shader", re.compile(r"^(?:wgpu|winit|nara_render_core|nara_render_host|nara_post_process|nara_ecs|bevy_ecs|nara_scene)$"),
        "--all-features", "--target", "all", edges="normal,build,dev",
    )


GRAPH_UI = {"fret-graph", "jellyflow", "jellyflow-layout"}
GRAPH_FEATURES = {"authoring", "shader-reflect", "shader-wesl", "graph-authoring"}


def check_graph_edges(graph, profile, cook=None):
    forbidden = set(GRAPH_UI)
    if cook != "3d" and any("graph-authoring" in features for features in graph.values()):
        raise SystemExit(f"{profile} enables graph-authoring")
    if cook is None:
        forbidden.update({"ron", "nara_shader_build"})
        forbidden.update(name for name in graph if RUNTIME_WESL.match(name) or re.match(
            r"^(?:nara[-_])?(?:shader|vfx)[-_]?graph(?:[-_].*)?$|^(?:nara[-_])?graph[-_](?:compiler|authoring)$", name))
        leaked = graph.get("nara_pbr_shader", set()) & GRAPH_FEATURES
        if leaked:
            raise SystemExit(f"{profile} enables nara_pbr_shader features {sorted(leaked)}")
    else:
        forbidden.update({"wgpu", "winit", "nara_render_3d", "nara_vfx_3d", "nara_world_3d"})
        if cook == "2d":
            forbidden.update({"nara_pbr_shader", "nara_gi_3d", "nara_sprite_3d", "nara_gridmap_3d", "nara_gridmap_3d_bridge"})
        elif "graph-authoring" not in graph.get("nara_pbr_shader", set()):
            raise SystemExit(f"{profile} requires nara_pbr_shader/graph-authoring")
    if leaked_packages := sorted(forbidden.intersection(graph)):
        raise SystemExit(f"{profile} contains forbidden normal dependencies {leaked_packages}")


def check_graph_authoring_boundaries(root=Path(".")):
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    if manifest["workspace"]["dependencies"].get("wgpu") != "=31.0.1":
        raise SystemExit('workspace must pin wgpu = "=31.0.1"')
    source = (root / "crates/nara_pbr_shader/src/lib.rs").read_text(encoding="utf-8")
    tokens = [token for token, _ in rust_tokens(source)]
    guard = ['#', '[', 'cfg', '(', 'feature', '=', '"graph-authoring"', ')', ']', 'pub']
    declarations = [i for i in range(len(tokens)) if tokens[i:i + 2] == ['mod', 'shader_graph']]
    if len(declarations) != 1 or tokens[declarations[0] - len(guard):declarations[0]] != guard:
        raise SystemExit("shader_graph must be gated by graph-authoring")
    for target in ((), ("--target", "wasm32-unknown-unknown")):
        for profile in ("default", *SHIPPING_PROFILES):
            flags = () if profile == "default" else ("--no-default-features", "--features", profile)
            options = ("-p", "nara", *flags, *target)
            check_graph_edges(resolved_features(*options, edges="normal"), options)
        for game in ("reference-game", "reference-game-3d"):
            for feature in ("desktop", "web"):
                options = ("--manifest-path", f"{game}/Cargo.toml", "--no-default-features",
                           "--features", feature, *target)
                check_graph_edges(resolved_features(*options, edges="normal"), options)
    for dimension in ("2d", "3d"):
        options = ("-p", "nara_cook", "--no-default-features", "--features", dimension, "--target", "all")
        check_graph_edges(resolved_features(*options, edges="normal"), options, dimension)


def check_runtime_wesl(package, *options):
    check_dependencies(package, RUNTIME_WESL, *options, edges="normal")


def check_stock_wasm_shader_compilers(profile):
    check_dependencies(
        "nara", STOCK_WASM_SHADER_COMPILERS, "--target", "wasm32-unknown-unknown",
        "--no-default-features", "--features", profile, edges="normal",
    )


DW10_CRATES = ("nara_telemetry", "nara_video", "nara_video_render", "nara_video_web", "nara_platform")
DW10_SDK = re.compile(r"^(?:ffmpeg|steamworks|eos[-_]sdk|libav(?:codec|format|util|filter|device))", re.I)
DW10_SHIPPING_BANS = re.compile(
    rf"{DW10_SDK.pattern}|^(?:nara_(?:telemetry|profiler|video|platform)|tracy|tracing[-_]tracy|rerun|"
    r"re_(?:sdk|log_types|entity_db|renderer))", re.I
)
DW10_FORBIDDEN_FEATURES = {
    (package, feature)
    for package in ("nara", "nara_app", "nara_ecs", "nara_window", "nara_render_core", "nara_render_host")
    for feature in ("profiling", "telemetry", "dev-profiler", "timestamp-support", "gpu-timestamps",
                    "gpu-resource-stats", "render-diagnostics")
} | {("bevy_ecs", "trace")} | {
    ("nara", feature) for feature in ("platform", "platform-mock", "video", "video-render", "video-web")
}
DW10_PURE = r"wgpu(?:-.*)?|winit|web-sys|nara_(?:window|render_.*|editor.*|ui)|fret(?:-.*)?|dockspace(?:-.*)?"
DW10_ISOLATION = {
    "nara_telemetry": DW10_PURE + r"|nara(?:_.*)?",
    "nara_video": DW10_PURE + r"|nara(?:_.*)?",
    "nara_platform": DW10_PURE + r"|nara_net|nara_save|reelback.*|libloading",
    "nara_video_render": r"nara_render_[23]d|nara_world_3d|winit",
    "nara_net": r"nara_platform",
    "nara_app": r"nara_platform",
}


def dw10_dependencies(manifest, inherited):
    for section in (manifest, manifest.get("workspace", {}), *manifest.get("target", {}).values()):
        for kind in ("dependencies", "build-dependencies", "dev-dependencies"):
            for alias, spec in section.get(kind, {}).items():
                if isinstance(spec, dict) and spec.get("workspace"):
                    spec = inherited.get(alias, {})
                yield spec.get("package", alias) if isinstance(spec, dict) else alias


def workspace_members(root):
    """Yield package directories, Cargo names and Rust source roots, including nested members."""
    manifest = root / "Cargo.toml"
    config = tomllib.loads(manifest.read_text(encoding="utf-8")) if manifest.exists() else {}
    workspace = config.get("workspace", {})
    # Small source-only fixtures may omit a workspace manifest.
    packages = {root}
    for pattern in workspace.get("members", ["crates/*", "tools/*"]):
        if pattern != ".":
            packages.update(path for path in root.glob(pattern) if path.is_dir())
    # Cargo also admits in-tree path dependencies (including nested crates)
    # without requiring a second entry under workspace.members.
    for spec in workspace.get("dependencies", {}).values():
        if isinstance(spec, dict) and "path" in spec:
            relative = Path(spec["path"])
            if not relative.is_absolute() and ".." not in relative.parts and (root / relative / "Cargo.toml").is_file():
                packages.add(root / relative)
    for pattern in workspace.get("exclude", []):
        packages.difference_update(root.glob(pattern))
    for directory in sorted(packages):
        manifest = directory / "Cargo.toml"
        data = tomllib.loads(manifest.read_text(encoding="utf-8")) if manifest.exists() else {}
        name = data.get("package", {}).get("name", "nara" if directory == root else directory.name)
        source = directory / "src"
        if any(Path(target.get("path", "src/main.rs")).parent == Path(".") for target in data.get("bin", [])):
            source = directory
        yield directory, name, source


def check_dw10_workspace_manifests(root=Path(".")):
    unstable = "web_sys_unstable_apis"
    members = list(workspace_members(root))
    paths = {directory / "Cargo.toml" for directory, _, _ in members}
    for lockfile in LOCKFILES:
        lock = root / lockfile
        paths.add(lock.with_name("Cargo.toml"))
        for package in tomllib.loads(lock.read_text(encoding="utf-8"))["package"]:
            if DW10_SDK.match(package["name"]):
                raise SystemExit(f"{lock}: forbidden SDK {package['name']}")
    config = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    inherited = config.get("workspace", {}).get("dependencies", {})
    for path in sorted(paths):
        source = path.read_text(encoding="utf-8")
        manifest = tomllib.loads(source)
        owner = manifest.get("package", {}).get("name", "")
        banned = DW10_ISOLATION.get(owner)
        for name in dw10_dependencies(manifest, inherited):
            if DW10_SDK.match(name) or (banned and re.fullmatch(banned, name)):
                raise SystemExit(f"{path}: forbidden DW-10 edge {owner} -> {name}")
        if unstable in source:
            raise SystemExit(f"{path}: forbidden {unstable}")
        if owner == "nara_platform" and {"dylib", "cdylib"}.intersection(manifest.get("lib", {}).get("crate-type", [])):
            raise SystemExit("nara_platform must not build a dynamic library")
    for crate in DW10_CRATES:
        lib = root / "crates" / crate / "src/lib.rs"
        tokens = [token for token, _ in rust_tokens(lib.read_text(encoding="utf-8"))]
        if tokens[:8] != ["#", "!", "[", "forbid", "(", "unsafe_code", ")", "]"]:
            raise SystemExit(f"{crate} requires #![forbid(unsafe_code)]")
        if crate == "nara_platform" and re.search(r'#!\s*\[\s*crate_type\s*=\s*"c?dylib"', lib.read_text(encoding="utf-8")):
            raise SystemExit("nara_platform must not build a dynamic library")
    sources = [*root.glob(".cargo/config*"), *root.glob(".github/workflows/*.y*ml")]
    for directory, _, source in members:
        sources.append(directory / "build.rs")
        sources.extend(source.rglob("*.rs"))
    for path in sources:
        if path.is_file() and unstable in path.read_text(encoding="utf-8"):
            raise SystemExit(f"{path}: forbidden {unstable}")
    if any(unstable in os.getenv(key, "") for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")):
        raise SystemExit(f"forbidden {unstable}")


def check_dw10_core_isolation():
    for owner, pattern in DW10_ISOLATION.items():
        check_dependencies(owner, re.compile(rf"^(?:{pattern})$"), "--all-features", "--target", "all")


def check_dw10_video_web_targets():
    features = ("--no-default-features", "--features", "video-web")
    check_dependencies("nara", re.compile(r"^(?:nara_video_web|web-sys)$"), *features)
    check_dependencies("nara", DW10_SDK, *features, *WASM_TARGET, required=("nara_video_web", "web-sys"))
    check_dependencies("nara_video_web", re.compile(r"^(?:web-sys|js-sys|wasm-bindgen.*)$"), "--all-features")


def check_dw10_profiler_features():
    args = ("-p", "nara_render_host", "--no-default-features", "--features", "winit")
    check_dw10_shipping_graph(resolved_features(*args), args)


def check_dw10_shipping_graph(graph, arguments):
    check_dependency_bans("shipping CLI", graph, re.compile(r"^clap(?:_.*)?$"), arguments)
    check_dependency_bans("DW-10 shipping", graph, DW10_SHIPPING_BANS, arguments)
    forbidden = {(name, feature) for name, features in graph.items() for feature in features
                 if (name, feature) in DW10_FORBIDDEN_FEATURES or
                 (name == "profiling" and feature not in {"default", "procmacros", "profiling-procmacros"})}
    if forbidden:
        raise SystemExit(f"DW-10 shipping feature leak {arguments}: {sorted(forbidden)}")


def dw10_shipping_profiles():
    for target in ((), WASM_TARGET):
        yield ("-p", "nara", *target)
        for profile in SHIPPING_PROFILES:
            yield ("-p", "nara", *target, "--no-default-features", "--features", profile)
        for game in ("reference-game", "reference-game-3d"):
            manifest = ("--manifest-path", f"{game}/Cargo.toml")
            yield (*manifest, *target)
            yield ("-p", f"nara-{game}", *manifest, "--no-default-features", "--features",
                   "web" if target else "desktop", *target)


def cargo_rows(arguments, edges):
    graph = subprocess.check_output(
        ["cargo", "tree", "--locked", "--color=never", "--edges", edges,
         "--prefix", "none", "--format", "{p}|{l}|{f}", *arguments], text=True,
    )
    return tuple(line.removesuffix(" (*)").rsplit("|", 2) for line in graph.splitlines())


@cache
def resolved_rows(arguments, edges):
    return cargo_rows(arguments, edges)


def check_dw10_shipping_licenses(arguments):
    for package, license_expr, _ in resolved_rows(arguments, "normal,build"):
        if re.search(r"\b(?:A|L)?GPL(?:\b|[0-9])", license_expr, re.I):
            raise SystemExit(f"DW-10 shipping license {package}: {license_expr} {arguments}")


def resolved_features(*arguments, edges="normal,build"):
    resolved = defaultdict(set)
    rows = resolved_rows if edges == "normal,build" else cargo_rows
    for package, _, features in rows(arguments, edges):
        name = package.split(maxsplit=1)[0]
        resolved[name].update(features.split(",") if features else ())
    return resolved


MCP_SCHEMA = Path("crates/nara_project/src/workflow/mcp/tools/schema.rs")
MCP_SCHEMA_MAX_BYTES = 16 * 1024


def check_dw10_frozen_sources(root=Path(".")):
    data = (root / MCP_SCHEMA).read_bytes().replace(b"\r\n", b"\n")
    if len(data) >= MCP_SCHEMA_MAX_BYTES:
        raise SystemExit("MCP schema must be below 16384 bytes")
    if re.search(rb'"[^"\n]*\blive\b[^"\n]*"', data):
        raise SystemExit("MCP schema must not advertise live capture")
    if b"sprite_slice" not in data or b"aseprite_slices" not in data:
        raise SystemExit("MCP asset schema must expose distinct sprite and Aseprite operations")
    if sum(len(text.splitlines()) for text in read_rust_sources(root / "src").values()) > 1500:
        raise SystemExit("DW-10 root src exceeds 1,500 Rust lines")


def check_play_features(*arguments, development=False):
    check_play_graph(resolved_features(*arguments), arguments, development=development)


def check_asset_watch_boundaries():
    for package, feature in (("nara_asset", "hot-reload"), ("nara", "asset-watch")):
        options = ("--no-default-features", "--features", feature)
        graph = resolved_features("-p", package, *options, edges="normal")
        check_dependency_bans(package, graph, re.compile(r"^(?:ron|zune-jpeg|image-webp|exr)$"), options)
        for owner, forbidden in (
            ("nara_asset_formats", {"authoring", "project-import", "image-import-raster", "hdr-import"}),
            ("nara_asset_authoring", {"authoring", "cook", "heightfield-import", "image-import-raster", "hdr-import"}),
        ):
            leaked = graph.get(owner, set()) & forbidden
            if leaked:
                raise SystemExit(f"{package}/{feature} enables project authoring in {owner}: {sorted(leaked)}")
        missing = sorted({"notify", "image"} - graph.keys())
        if missing:
            raise SystemExit(f"{package}/{feature} is missing required packages: {', '.join(missing)}")


def check_narrative_boundaries():
    check_dependencies(
        "nara_narrative",
        re.compile(r"^(?:wgpu(?:-.*)?|winit|nara_scene(?:_data)?|nara_ui|nara_audio|nara_physics(?:2d|3d)?|nara_render_.*)$"),
        "--all-features",
        "--target",
        "all",
    )
    check_dependencies(
        "nara_narrative",
        re.compile(r"^(?:ron|serde_json|nara_asset_authoring)$"),
        "--no-default-features",
        "--features",
        "runtime",
        "--target",
        "all",
    )
    for profile in SHIPPING_PROFILES:
        check_dependencies(
            "nara",
            re.compile(r"^nara_narrative$"),
            "--no-default-features",
            "--features",
            profile,
            edges="normal",
        )


def check_reference_game_defaults(game, *target):
    package = f"nara-{game}"
    options = ("--manifest-path", f"{game}/Cargo.toml", *target)
    graph = resolved_features(*options)
    if "editor-play" in graph.get(package, set()):
        raise SystemExit(f"{game} enables editor-play by default")
    forbidden = re.compile(rf"{SHIPPING_BANS.pattern}|^nara_asset_authoring$|{STOCK_AI_BANS.pattern}|{STOCK_NET_BANS.pattern}")
    check_dependency_bans(package, graph, forbidden, options)
    check_play_graph(graph, options)


def check_reference_game_profiles(game):
    package = f"nara-{game}"
    manifest = ("--manifest-path", f"{game}/Cargo.toml", "--no-default-features")
    if game == "reference-game":
        for target in ((), ("--target", "wasm32-unknown-unknown")):
            check_dependencies(package, re.compile(rf"^(?:{FLAT_PROFILE_BANS})$"), *manifest,
                               "--features", "desktop", *target, edges="normal")
    for feature, target in (("desktop", ()), ("web", ("--target", "wasm32-unknown-unknown"))):
        check_reference_game_defaults(game, *target)
        options = (*manifest, "--features", feature, *target)
        graph = check_game_ui(package, *options)
        forbidden = rf"{SHIPPING_ASSET_BANS.pattern}|{STOCK_AI_BANS.pattern}|{STOCK_NET_BANS.pattern}|^{'zstd-sys' if feature == 'web' else 'web-sys'}$"
        if game == "reference-game":
            forbidden += rf"|^(?:{FLAT_PROFILE_BANS})$"
        allowed = fret_bitmap_png(package, *options) if "png" in graph else ()
        check_dependencies(package, re.compile(forbidden), *options, allowed=allowed)
        check_play_features("-p", package, *options)
        check_runtime_wesl(package, *options)
    check_play_features(*manifest, "--features", "editor-play", development=True)


def check_play_graph(graph, arguments, *, development=False):
    if not development:
        check_dependency_bans("shipping CLI", graph, re.compile(r"^clap(?:_.*)?$"), arguments)
    found = {
        f"{name}/{feature}"
        for name, features in graph.items()
        for feature in features
    }
    if "hodox-grid/std" in found:
        raise SystemExit(f"Unexpected hodox-grid/std for {' '.join(arguments)}")
    authoring = found & {
        "nara_asset/authoring", "nara_asset/cook", "nara_asset/image-import",
        "nara_scene/authoring", "nara_scene/cook",
    }
    if authoring and not development:
        raise SystemExit(f"Unexpected authoring features for {' '.join(arguments)}: {sorted(authoring)}")
    if not development:
        debug = found & {
            "nara_ui/debug-hud",
            "nara_ui/ui-inspect",
            "nara_render_core/debug-draw",
            "nara_render_frame/debug-draw",
            "nara_render_core/gpu-timestamps",
            "nara_render_host/gpu-timestamps",
            "nara_render_host/render-diagnostics",
        }
        if debug:
            raise SystemExit(f"Unexpected debug features for {' '.join(arguments)}: {sorted(debug)}")
    if "--features" in arguments:
        profile = arguments[arguments.index("--features") + 1]
        if profile.split(",", 1)[0] in ("2d", "full-2d"):
            if "nara_pbr_shader" in graph:
                raise SystemExit(f"Unexpected 3D material shaders for {' '.join(arguments)}")
            if "nara_vfx_3d" in graph:
                raise SystemExit(f"Unexpected 3D VFX for {' '.join(arguments)}")
    play = found & {"nara_window/supervised-play", "nara/dev-agent", "nara_render_host/dev-runtime"}
    if not development:
        play.update(item for item in found if item.rsplit("/", 1)[1] in {
            "ui-inspect", "dev-agent", "supervised-play", "dev-runtime",
        })
    play.update(DEV_SESSION_PACKAGES & graph.keys())
    if "nara_dev_protocol" in graph:
        play.add("nara_dev_protocol")
    expected = {"nara_dev_protocol", "nara_window/supervised-play"} if development else set()
    if development and "editor-play" in arguments:
        expected |= {"nara_dev_runtime", "nara/dev-agent", "nara_render_host/dev-runtime"}
    if play != expected:
        raise SystemExit(f"Unexpected Play feature graph for {' '.join(arguments)}: {sorted(play)}")

    if not development:
        profiles = {part for arg in arguments for part in arg.split(",")}
        if profiles & {"full-2d", "nav-2d"}:
            if graph.get("hodox-grid") != set():
                raise SystemExit(f"Expected hodox-grid with empty features for {' '.join(arguments)}")
        elif profiles & {"2d", "3d", "full-3d", "nav-3d", "reference-game-3d/Cargo.toml", "nara-reference-game-3d", "reference-game-3d"}:
            if "hodox-grid" in graph:
                raise SystemExit(f"Unexpected hodox-grid for {' '.join(arguments)}")
        elif "hodox-grid" in graph and graph["hodox-grid"] != set():
            raise SystemExit(f"Expected hodox-grid with empty features for {' '.join(arguments)}")


def fret_bitmap_png(package, *options):
    # Fret v1 rasterizes PNG strikes embedded in OpenType fonts. Keep the codec
    # ban for every other consumer, including Nara's image authoring pipeline.
    dependents = packages("-p", package, *options, "--invert", "png", "--depth", "1")
    return ("png",) if dependents == {"png", "fret-render"} else ()


def check_shipping_profile_selection(profile, forbidden, *target):
    options = (*target, "--no-default-features", "--features", profile)
    default = resolved_features(*options)
    explicit = resolved_features("-p", "nara", *options)
    allowed = fret_bitmap_png("nara", *options) if profile.startswith("full-") and "png" in default else ()
    check_dependency_bans("nara", default.keys() - {"nara"}, forbidden, options, allowed)
    check_play_graph(default, options)
    if default != explicit:
        differences = []
        for name in sorted(default.keys() | explicit.keys()):
            if name not in explicit:
                differences.append(f"{name} is present only with default selection")
            elif name not in default:
                differences.append(f"{name} is present only with -p nara")
            elif default[name] != explicit[name]:
                differences.append(
                    f"{name} features {sorted(default[name])} vs {sorted(explicit[name])}"
                )
        raise SystemExit(f"Default members differ from -p nara for {' '.join(options)}: "
                         + "; ".join(differences))
    if profile in ("3d", "full-3d") and not {"runtime", "wgpu"} <= default.get("nara_vfx_3d", set()):
        raise SystemExit(f"nara {profile} must include 3D VFX simulation and rendering")


def tool_commands(root):
    qualify = "tools/webgpu_e2e/qualify.py"
    builds = []
    for node in ast.walk(ast.parse((root / qualify).read_text(encoding="utf-8"), filename=qualify)):
        if isinstance(node, ast.Call):
            match node.args:
                case [
                    ast.List(elts=[ast.Starred(value=ast.Name(id="CARGO")), ast.Constant(value="build"), *options]),
                    ast.Name(id="REPO"),
                    *_,
                ]:
                    builds.append((f"{qualify}:{node.lineno}",
                                   ["build", *(ast.literal_eval(option) for option in options)], "nara"))
    if not builds:
        raise SystemExit(f"{qualify} is missing a Cargo build command for the CLI")
    yield from builds

    command = re.compile(r"\bcargo(?:\s+\+\S+)?\s+((?:build|run|install)\b[^`\r\n]*)")
    for document in TOOL_COMMAND_DOCS:
        for line_number, line in enumerate((root / document).read_text(encoding="utf-8").splitlines(), 1):
            for match in command.finditer(line):
                yield f"{document}:{line_number}", shlex.split(match[1]), None


def check_ecs_dependencies(packages):
    # Cargo reports the original package name even for renamed and inherited dependencies.
    for package in packages:
        if package["name"] in {"nara_ecs", "nara_ecs_derive", "nara_app"}:
            continue
        for dependency in package["dependencies"]:
            if dependency["name"] in {"bevy_ecs", "bevy_ecs_macro_logic"}:
                kind = dependency["kind"] or "normal"
                raise SystemExit(
                    f'{package["name"]} has a direct {kind} dependency on {dependency["name"]}. '
                    'Use nara_ecs instead.'
                )


def check_workspace_manifests(root=Path(".")):
    for lockfile in LOCKFILES:
        workspace = (root / lockfile).parent
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            cwd=workspace, encoding="utf-8",
        ))
        for package in metadata["packages"]:
            for dep in package.get("dependencies", []):
                # Metadata resolves dependency aliases, including target-specific and optional edges.
                if UPSCALER_SDK.match(dep["name"]):
                    raise SystemExit(f"{package['name']} declares forbidden upscaler SDK {dep['name']}")
            # Cargo has already parsed [features] for every member, including the facade.
            for feature in package.get("features", {}):
                if feature.startswith("legacy-"):
                    raise SystemExit(f"{package['name']} declares retired feature {feature}")
        check_ecs_dependencies(metadata["packages"])
        if workspace == root:
            check_tool_targets(root, metadata["packages"])


DATA_CRATES = {
    "nara_platform", "nara_video", "nara_telemetry",
    *ASSET_CRATES,
    "nara_core", "nara_ecs", "nara_reflect", "nara_scene_data", "nara_render_data",
    "nara_render_data_3d", "nara_sprite_anim",
    "nara_render_settings", "nara_manifest", "nara_dev_protocol", "nara_import_baozi", "nara_project",
}
HEAVY_DEPENDENCIES = {
    "wgpu", "winit", "nara_render_core", "nara_render_host", "nara_render_2d", "nara_render_3d",
    "nara_window",
}
CRATES_2D = {"nara_render_2d", "nara_physics2d"}
CRATES_3D = {
    "nara_render_3d", "nara_render_data_3d", "nara_physics3d", "nara_world_3d", *RENDER_3D_EXTENSIONS,
}
FLAT_PROFILE_BANS = "|".join(sorted(CRATES_3D | {
    "nara_pbr_shader", "rerecast", "nara_sprite_3d", "nara_gridmap_3d", "nara_gridmap_3d_bridge",
}))
WARN_REQUIRED_DEPTH = 7
MAX_REQUIRED_DEPTH = 7
WARN_FULL_DEPTH = 16
MAX_FULL_DEPTH = 16


def manifest_dependencies(manifest, inherited):
    # Dev dependencies can legitimately point back to a consumer in its test harness.
    for section in (manifest, *manifest.get("target", {}).values()):
        for kind in ("dependencies", "build-dependencies"):
            for alias, spec in section.get(kind, {}).items():
                spec = spec if isinstance(spec, dict) else {}
                source = inherited.get(alias, {}) if spec.get("workspace") else spec
                name = source.get("package", alias) if isinstance(source, dict) else alias
                yield name, spec.get("optional", False)


def longest_dependency_path(graph, order):
    paths = {}
    for name in order:
        tail = max((paths[dep] for dep in sorted(graph[name])), key=len, default=())
        paths[name] = (name, *tail)
    return max(paths.values(), key=len, default=())


def check_workspace_dag_health(root=Path(".")):
    """Check all declared production edges and return required and full depths in edges (ex proc-macros)."""
    workspace = root / "Cargo.toml"
    config = tomllib.loads(workspace.read_text(encoding="utf-8")) if workspace.exists() else {}
    inherited = config.get("workspace", {}).get("dependencies", {})
    manifests = {}
    crate_paths = [directory / "Cargo.toml" for directory, _, _ in workspace_members(root) if directory != root]
    if not crate_paths:
        raise SystemExit(f"No crate manifests found under {root / 'crates'}")
    for path in crate_paths:
        if not path.is_file():
            continue
        manifest = tomllib.loads(path.read_text(encoding="utf-8"))
        manifests[manifest["package"]["name"]] = manifest
    if "package" in config:
        manifests[config["package"]["name"]] = config

    proc_macros = {
        name for name, manifest in manifests.items()
        if manifest.get("lib", {}).get("proc-macro")
    }
    full = {name: set() for name in manifests}
    full_no_pm = {name: set() for name in manifests}
    required_no_pm = {name: set() for name in manifests}
    for name, manifest in manifests.items():
        for dep, optional in manifest_dependencies(manifest, inherited):
            if name in DATA_CRATES and (dep in HEAVY_DEPENDENCIES or re.match(EDITOR_PACKAGE_PATTERN, dep)):
                raise SystemExit(f"Forbidden pure-data dependency: {name} -> {dep}")
            if (name in CRATES_2D and dep in CRATES_3D) or (name in CRATES_3D and dep in CRATES_2D):
                raise SystemExit(f"Forbidden cross-dimension dependency: {name} -> {dep}")
            if dep in manifests:
                full[name].add(dep)
                if dep not in proc_macros:
                    full_no_pm[name].add(dep)
                    if not optional:
                        required_no_pm[name].add(dep)

    try:
        order = list(TopologicalSorter(full).static_order())
    except CycleError as error:
        raise SystemExit("Workspace dependency cycle: " + " -> ".join(reversed(error.args[1]))) from error
    # A topological order of the full graph is also valid for its subgraphs.
    req_path = longest_dependency_path(required_no_pm, order)
    req_depth = len(req_path) - 1
    if req_depth > MAX_REQUIRED_DEPTH:
        raise SystemExit(
            f"Required DAG depth {req_depth} exceeds {MAX_REQUIRED_DEPTH}: {' -> '.join(req_path)}"
        )
    if req_depth > WARN_REQUIRED_DEPTH:
        print(
            f"Warning: Required DAG depth {req_depth} exceeds {WARN_REQUIRED_DEPTH}: {' -> '.join(req_path)}"
        )
    full_path = longest_dependency_path(full_no_pm, order)
    full_depth = len(full_path) - 1
    if full_depth > MAX_FULL_DEPTH:
        raise SystemExit(
            f"Full DAG depth {full_depth} exceeds {MAX_FULL_DEPTH}: {' -> '.join(full_path)}"
        )
    if full_depth > WARN_FULL_DEPTH:
        print(
            f"Warning: Full DAG depth {full_depth} exceeds {WARN_FULL_DEPTH}: {' -> '.join(full_path)}"
        )
    return req_depth, full_depth


def check_dev_session_profiles():
    selected = ("--no-default-features", "--features", "workflow")
    forbidden = re.compile(r"^nara_dev_runtime$")
    check_dependencies("nara_project", re.compile(r"^clap(?:_.*)?$"), "--all-features", "--target", "all")
    check_dependencies("nara_project", forbidden, "--no-default-features")
    check_dependencies("nara_project", forbidden, *selected, "--target", "wasm32-unknown-unknown")
    check_dependencies("nara_project", re.compile(r"^syn$"), "--no-default-features", edges="no-proc-macro")
    check_dependencies("nara_project", re.compile(r"^syn$"), *selected, "--target", "wasm32-unknown-unknown", edges="no-proc-macro")
    check_dependencies("nara_project", re.compile(r"^(?:winit|wgpu|nara_dev_runtime)$"), *selected, required=("syn",))


def check_tool_targets(root, packages):
    packages_by_name = {package["name"]: package for package in packages}
    packages_by_manifest = {
        Path(package["manifest_path"]).resolve(): package for package in packages
    }
    selectors = {"-p", "--package", "--path", "--bin", "--example", "--manifest-path"}
    for location, (command, *arguments), required_binary in tool_commands(root):
        options = {}
        tokens = iter(arguments)
        for token in tokens:
            if token == "--":
                break
            key, equals, value = token.partition("=")
            if key in selectors:
                options[key] = value if equals else next(tokens, "")
        if required_binary is not None and options.get("--bin") != required_binary:
            raise SystemExit(f"{location} must build --bin {required_binary}")
        if not options:
            continue
        if command == "install":
            if "--path" not in options:
                continue
            owner = options["--path"]
            package = packages_by_manifest.get((root / owner / "Cargo.toml").resolve())
        else:
            named_package = options.get("-p", options.get("--package"))
            manifest = options.get("--manifest-path")
            if named_package is None and manifest is not None:
                owner = manifest
                package = packages_by_manifest.get((root / manifest).resolve())
                if package is None and required_binary is None:
                    continue  # Standalone consumers have their own lockfiles and targets.
            else:
                owner = named_package or "nara"
                package = packages_by_name.get(owner)
        if package is None:
            raise SystemExit(f"{location} references unknown workspace package {owner}")
        for kind in ("bin", "example"):
            target = options.get(f"--{kind}")
            if target is not None and not any(
                entry["name"] == target and kind in entry["kind"] for entry in package["targets"]
            ):
                raise SystemExit(f"{location} references unknown {kind} target {target} in {package['name']}")
        if package["name"] in ("nara_cli", "nara_shot") and "--bin" not in options:
            raise SystemExit(f"{location} must select the {package['name']} binary with --bin")
        if command in ("run", "install") and "--example" not in options and not any(
            "bin" in entry["kind"] for entry in package["targets"]
        ):
            raise SystemExit(f"{location} selects {package['name']}, which has no binary target")


REGISTRY_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
COMMON_PINS = {
    "wgpu": "31.0.1", "verim": "0.4.4", "wasm-bindgen": "0.2.132",
    "wasm-bindgen-futures": "0.4.82", "web-sys": "0.3.109", "js-sys": "0.3.109", "rtrb": "0.4.1",
}
REELBACK_VERSION = "0.2.0"
BARYX_VERSION = "0.7.0"
AFTERPOSE_VERSION = "0.6.0"
REELBACK_PACKAGES = (
    *NET_CORE, "reelback-baryx", "reelback-relay", "reelback-simnet", "reelback-trace",
    "reelback-driver-tokio", "reelback-udp", "reelback-ws", "reelback-webtransport-native", "reelback-webtransport-web",
)
BARYX_PACKAGES = ("baryx-2d", "baryx-3d", "baryx-character", "baryx-core", "baryx-foundation",
                  "baryx-geom2d", "baryx-geom3d", "baryx-vhacd")


def check_registry_identities(path, entries):
    identities = defaultdict(list)
    pins = COMMON_PINS.copy()
    pins["afterpose"] = AFTERPOSE_VERSION
    if path in ("Cargo.lock", "reference-game-3d/Cargo.lock"):
        pins["afterpose-baozi"] = AFTERPOSE_VERSION
    if path == "Cargo.lock":
        pins.update(dict.fromkeys(REELBACK_PACKAGES, REELBACK_VERSION))
        pins.update(dict.fromkeys(BARYX_PACKAGES, BARYX_VERSION))
        pins["afterpose-baryx"] = AFTERPOSE_VERSION
        pins["spine2d"] = "0.7.1"
    for entry in entries:
        name = entry["name"]
        if UPSCALER_SDK.match(name):
            raise SystemExit(f"{path} resolves forbidden upscaler SDK {name}")
        if name.startswith("reelback"):
            if path != "Cargo.lock":
                raise SystemExit(f"{path} resolves forbidden package {name}")
            pins[name] = REELBACK_VERSION
        elif name == "spine2d" or name.startswith("spine2d-"):
            if path != "Cargo.lock":
                raise SystemExit(f"{path} resolves forbidden package {name}")
            pins[name] = pins["spine2d"]
        elif name.startswith("baryx-"):
            pins[name] = BARYX_VERSION
        elif name.startswith("afterpose-"):
            pins[name] = AFTERPOSE_VERSION
        if name in pins:
            identities[name].append((entry["version"], entry.get("source")))
    for name, version in pins.items():
        if identities[name] != [(version, REGISTRY_SOURCE)]:
            raise SystemExit(f"{path} must resolve one crates.io {name} {version}, found {identities[name]}")


def check_locked_versions():
    root = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    release = root["workspace"]["package"]["version"]
    manifests = [directory / "Cargo.toml" for directory, _, _ in workspace_members(Path("."))]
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
            if re.match(r"^(?:open[-_]gpui|gpui|dear[-_]imgui)(?:[-_]|$)", entry["name"]):
                raise SystemExit(
                    f"{path} resolves retired UI toolkit package {entry['name']}"
                )
            if path != "Cargo.lock" and re.match(r"^nara[-_]editor(?:[-_]|$)", entry["name"]):
                raise SystemExit(f"{path} resolves editor package {entry['name']}")
            if entry["name"].startswith("fret-") and entry.get("source") != FRET_SOURCE:
                raise SystemExit(
                    f"{path} resolves {entry['name']} from {entry.get('source')!r}, expected {FRET_SOURCE}"
                )
            if re.match(r"^nara(?:[-_]|$)", entry["name"]) and "source" not in entry:
                if entry["version"] != release:
                    raise SystemExit(f"{path} has {entry['name']} {entry['version']}, expected {release}")
        check_registry_identities(path, entries)
        if path == "Cargo.lock":
            dopesheet = [entry["version"] for entry in entries if entry["name"] == "dopesheet"]
            if dopesheet != ["0.6.0"]:
                raise SystemExit(f"{path} must resolve one dopesheet 0.6.0 package, found {dopesheet}")


_RUST_TOKEN = re.compile(
    r'//[^\n]*|/\*|(?:b|c)?r(?P<hashes>\#*)".*?"(?P=hashes)'
    r"|b?'(?:\\.|[^'\\])'"
    r'|(?:b|c)?"(?:\\.|[^"\\])*"|r\#\w+|\w+|\S', re.DOTALL
)
_RUST_DELIMITERS = {"(": ")", "[": "]", "{": "}"}


def rust_tokens(source):
    """Skip comments and keep strings intact, including raw strings in embedded Rust."""
    position = 0
    while match := _RUST_TOKEN.search(source, position):
        position = match.end()
        token = match.group()
        if token == "/*":
            depth = 1
            for marker in re.finditer(r"/\*|\*/", source[position:]):
                depth += 1 if marker.group() == "/*" else -1
                if depth == 0:
                    position += marker.end()
                    break
        elif not token.startswith("//"):
            yield token, match.start()


def rust_string_value(token):
    if token.startswith('r') and '"' in token:
        return token[token.index('"') + 1:token.rindex('"')]
    if not token.startswith('"'):
        return None

    def unescape(match):
        escape = match.group()
        if escape.startswith(r"\u{"):
            return chr(int(escape[3:-1].replace("_", ""), 16))
        if escape.startswith("\\\n"):
            return ""
        return ast.literal_eval('"' + escape + '"')

    return re.sub(r"\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|\n\s*|.)", unescape, token[1:-1])


def rust_group_end(tokens, start):
    closing = [_RUST_DELIMITERS[tokens[start]]]
    for index in range(start + 1, len(tokens)):
        token = tokens[index]
        if token == closing[-1]:
            closing.pop()
            if not closing:
                return index
        elif token in _RUST_DELIMITERS:
            closing.append(_RUST_DELIMITERS[token])
    return len(tokens)


def rust_include_path(tokens, start, package):
    """Decode the source path, keeping generated OUT_DIR inputs outside the archive check."""
    if start >= len(tokens):
        return None
    literal = rust_string_value(tokens[start])
    if literal is not None:
        return literal, None
    if (start + 6 >= len(tokens) or tokens[start:start + 2] != ["concat", "!"]
            or tokens[start + 2] not in _RUST_DELIMITERS):
        return None
    env = start + 3
    if tokens[env:env + 2] != ["env", "!"] or tokens[env + 2] not in _RUST_DELIMITERS:
        return None
    variable = rust_string_value(tokens[env + 3])
    if variable == "OUT_DIR":
        return None
    env_end = rust_group_end(tokens, env + 2)
    end = rust_group_end(tokens, start + 2)
    if variable != "CARGO_MANIFEST_DIR" or env_end + 1 >= end or tokens[env_end + 1] != ",":
        return None
    suffix = []
    for index in range(env_end + 2, end, 2):
        part = rust_string_value(tokens[index])
        if part is None or (index + 1 < end and tokens[index + 1] != ","):
            return None
        suffix.append(part)
    reference = "".join(suffix)
    return f'env!("CARGO_MANIFEST_DIR") + {reference!r}', Path(str(package) + reference.replace("\\", "/"))


def rust_literal_path(directory, reference):
    path = reference.replace("\\", "/")
    if Path(path).is_absolute() or PureWindowsPath(path).drive or path.startswith("/"):
        return None
    return directory / path


def rust_file_references(source, path, package, crate_root=False):
    indexed = list(rust_tokens(source))
    tokens = [token for token, _ in indexed]
    directory = path.parent
    inline_base = directory if crate_root or path.name in {"lib.rs", "main.rs", "mod.rs"} else path.with_suffix("")
    for index, (token, _) in enumerate(indexed[:-3]):
        if (token in {"include", "include_bytes", "include_str"} and tokens[index + 1] == "!"
                and tokens[index + 2] in _RUST_DELIMITERS):
            included = rust_include_path(tokens, index + 3, package)
            if included is not None:
                reference, manifest_path = included
                target = manifest_path if manifest_path is not None else rust_literal_path(directory, reference)
                yield indexed[index + 3][1], reference, target

    # A brace may open a module or an ordinary Rust block. Only modules change the base
    # for nested #[path] declarations. include! keeps using the physical source directory.
    braces = []
    module_directories = ()
    paths = []
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if tokens[index:index + 2] == ["#", "["]:
            end = rust_group_end(tokens, index + 1)
            for value in range(index + 4, end):
                if tokens[value - 2:value] == ["path", "="]:
                    reference = rust_string_value(tokens[value])
                    if reference is not None:
                        paths.append((indexed[value][1], reference, tokens[index + 2] == "cfg_attr"))
            index = end + 1
            continue
        if token == "pub":
            index += 1
            if tokens[index:index + 1] == ["("]:
                index = rust_group_end(tokens, index) + 1
            continue
        if token == "mod" and index + 2 < len(tokens):
            name, delimiter = tokens[index + 1:index + 3]
            if re.fullmatch(r"(?:r\#)?\w+", name) and delimiter in {";", "{"}:
                bases = module_directories or (directory,)
                targets = []
                for base in bases:
                    for offset, reference, _ in paths:
                        target = rust_literal_path(base, reference)
                        yield offset, reference, target
                        if target is not None:
                            targets.append(target)
                if delimiter == "{":
                    if all(conditional for _, _, conditional in paths):
                        for base in module_directories or (inline_base,):
                            targets.append(base / name.removeprefix("r#"))
                    braces.append(module_directories)
                    module_directories = tuple(dict.fromkeys(targets))
                index += 3
                paths.clear()
                continue
        if token == "{":
            braces.append(module_directories)
        elif token == "}" and braces:
            module_directories = braces.pop()
        paths.clear()
        index += 1


def cargo_crate_roots(package):
    manifest = package / "Cargo.toml"
    if not manifest.is_file():
        return set()
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    targets = [data.get("lib", {})]
    for kind in ("bin", "example", "test", "bench"):
        targets.extend(data.get(kind, []))
    roots = {package / target["path"] for target in targets if "path" in target}
    build = data.get("package", {}).get("build", "build.rs")
    if isinstance(build, str):
        roots.add(package / build)
    return roots


def check_packaging_escapes(root=Path(".")):
    """Cargo omits nested packages from their parents' source archives."""
    root = root.resolve()
    workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]
    packages = {root}
    excluded = {(root / path).resolve() for path in workspace.get("exclude", [])}
    for pattern in workspace.get("members", []):
        if pattern == ".":
            continue
        packages.update(path.resolve() for path in root.glob(pattern) if path.is_dir())
    boundaries = packages | excluded
    errors = []
    for package in sorted(packages):
        crate_roots = cargo_crate_roots(package)
        for directory, children, files in os.walk(package):
            directory = Path(directory)
            children[:] = [name for name in children
                           if name not in {".git", "repo-ref", "target", "node_modules"}
                           and directory / name not in boundaries]
            for name in files:
                if not name.endswith(".rs"):
                    continue
                path = directory / name
                source = path.read_text(encoding="utf-8")
                if "include" not in source and "path" not in source:
                    continue
                crate_root = path in crate_roots or directory.relative_to(package).as_posix() in {
                    "src/bin", "tests", "benches", "examples",
                }
                for offset, reference, target in rust_file_references(source, path, package, crate_root):
                    owner = None
                    if target is not None:
                        if ".." in target.parts:
                            cursor = Path(target.anchor) if target.anchor else Path(".")
                            for part in target.parts[1 if target.anchor else 0:]:
                                if part == "..":
                                    if not cursor.is_dir():
                                        line = source.count("\n", 0, offset) + 1
                                        errors.append(
                                            f"{path.relative_to(root)}:{line} traverses missing directory "
                                            f"{cursor.relative_to(root) if cursor.is_relative_to(root) else cursor} "
                                            f"before '..' via {reference} (fails on POSIX)"
                                        )
                                        break
                                    cursor = cursor.parent
                                else:
                                    cursor = cursor / part
                        target = target.resolve()
                        owner = next((p for p in (target, *target.parents) if p in boundaries), None)
                    if owner != package:
                        line = source.count("\n", 0, offset) + 1
                        errors.append(f"{path.relative_to(root)}:{line} escapes package "
                                      f"{package.relative_to(root)} via {reference}")
    if errors:
        raise SystemExit("\n".join(sorted(errors)))


# Concrete nextest identities, including unit tests outside tests/integration.
CAMERA_GPU_TESTS = {
    "nara_render_2d": (
        "gpu::sprite_tile::tests::native::meshes::mesh_pixels_follow_the_extracted_parallax_switch_after_live_camera_edits",
    ),
    "nara_post_process::integration": (
        "renderer::post_process::chain::frozen_identity_lut_blends_linear_ramp_within_two_lsb",
        "renderer::post_process::chain::pixel_canvas_checkerboard_respects_physical_fit_and_independent_sampling",
    ),
    "nara_world_3d::integration": (
        "ocean_volumetrics::native::msaa_changes_reset_geometry_on_both_edges_even_after_a_failed_submission",
        "ocean_volumetrics::native::godray_history_tracks_admitted_shadows_and_resolution_but_not_intensity",
        "ocean_volumetrics::native::lut_slot_swap_preserves_lighting_history_while_domain_and_content_changes_reset_it",
    ),
    "nara_post_process_3d::temporal_post_process": (
        "mirrored_camera_preserves_single_sided_draws_and_publishes_its_origin_domain",
        "depth_of_field_separates_near_focus_and_far_layers",
    ),
    "nara_shot::bin/nara-shot": ("smoke::captures_multiple_cameras_with_aovs_and_visual_probes",),
}


def gpu_rule_body(line):
    rule = line.strip().removeprefix("|").strip()
    if rule.startswith("(") and rule.endswith(")"):
        rule = rule[1:-1].strip()
    return rule


GPU_BINARY_SELECTOR = "binary_id(/_gpu$/)"
GPU_MODULE_SELECTOR = "test(/(^|::)gpu_native::/)"


def gpu_selector_ids(selector, binaries=()):
    # Resolve conventions against the same inventory used for coverage or
    # memory-heavy priority. Keep all other selectors finite and anchored.
    if selector == GPU_BINARY_SELECTOR:
        return tuple(binary for binary in binaries if binary.endswith("_gpu"))
    if selector in (GPU_MODULE_SELECTOR, "all()"):
        return tuple(binaries)
    if match := re.fullmatch(r"package\(=?([\w-]+)\)", selector):
        return tuple(binary for binary in binaries if binary.partition("::")[0] == match[1])
    if match := re.fullmatch(r"binary_id\(=([\w:/-]+)\)", selector):
        return (match[1],)
    if match := re.fullmatch(r"binary_id\(/\^\(([\w:-]+(?:\|[\w:-]+)+)\)\$/\)", selector):
        return tuple(match[1].split("|"))
    raise SystemExit(f"unsupported nextest GPU selector: {selector}")


def nextest_rule_binaries(line, binaries=()):
    selector, separator, predicate = gpu_rule_body(line).partition(" & ")
    if separator and (
        selector == GPU_MODULE_SELECTOR or not re.fullmatch(r"test\((?:=?[\w:]+|/[^/]+/)\)", predicate)
    ):
        raise SystemExit(f"unsupported nextest GPU selector: {line}")
    return gpu_selector_ids(selector, binaries)


def gpu_rule_matches(line, binary, test):
    """Match one positive disjunct in the repository's line-oriented nextest filters."""
    selector, _, predicate = gpu_rule_body(line).partition(" & ")
    if binary not in gpu_selector_ids(selector, (binary,)):
        return False
    if selector == GPU_MODULE_SELECTOR:
        predicate = selector
    if not predicate or predicate == f"test(={test})":
        return True
    if substring := re.fullmatch(r"test\(([\w:]+)\)", predicate):
        return substring[1] in test
    pattern = re.fullmatch(r"test\(/(.+)/\)", predicate)
    return bool(pattern and re.search(pattern[1], test))


GPU_REASON = re.compile(r"wgpu|vulkan|gpu|adapter|metal|dx12", re.I)


def rust_test_cases(path, binary, prefix="", ancestors=()):
    """Follow Rust modules and literal include! calls without adding a module for an include."""
    if not path.is_file() or path in ancestors:
        return
    source = path.read_text(encoding="utf-8")
    if not any(marker in source for marker in ("mod ", "test", "ignore", "include")):
        return
    tokens = [token for token, _ in rust_tokens(source)]
    base = path.parent if not ancestors or path.name == "mod.rs" else path.with_suffix("")

    def walk(start, end, directory, names, path_base):
        index = start
        attrs = {}
        while index < end:
            token = tokens[index]
            if tokens[index:index + 2] == ["#", "["]:
                stop = rust_group_end(tokens, index + 1)
                attrs[tokens[index + 2]] = tokens[index + 3:stop]
                index = stop + 1
                continue
            if token in {"pub", "async", "unsafe", "const"}:
                index += 1
                if token == "pub" and tokens[index:index + 1] == ["("]:
                    index = rust_group_end(tokens, index) + 1
                continue
            if tokens[index:index + 3] == ["include", "!", "("]:
                stop = rust_group_end(tokens, index + 2)
                args = tokens[index + 3:stop]
                if args and args[1:] in ([], [","]):
                    literal = rust_string_value(args[0])
                    if literal and not Path(literal).is_absolute():
                        target = (path.parent / literal).resolve()
                        yield from rust_test_cases(target, binary, names, ancestors + (path,))
                index = stop + 1
            elif token == "mod" and index + 2 < end:
                name, delimiter = tokens[index + 1:index + 3]
                child = names + name + "::"
                override = attrs.get("path")
                target = path_base / rust_string_value(override[-1]) if override else directory / name
                if delimiter == "{":
                    stop = rust_group_end(tokens, index + 2)
                    yield from walk(index + 3, stop, target, child, target)
                    index = stop + 1
                else:
                    if not override:
                        file = target.with_suffix(".rs")
                        target = file if file.is_file() else target / "mod.rs"
                    yield from rust_test_cases(target.resolve(), binary, child, ancestors + (path,))
                    index += 3
            else:
                if token == "fn" and ("test" in attrs or "ignore" in attrs):
                    reason = rust_ignore_reason(attrs["ignore"], path) if "ignore" in attrs else ""
                    yield binary, names + tokens[index + 1], "ignore" in attrs, bool(GPU_REASON.search(reason)), path
                index = rust_group_end(tokens, index) + 1 if token in _RUST_DELIMITERS else index + 1
            attrs.clear()

    yield from walk(0, len(tokens), base, prefix, path.parent)


def rust_ignore_reason(args, path):
    reason = rust_string_value(args[1]) if len(args) == 2 and args[0] == "=" else None
    if not reason or not reason.strip():
        raise SystemExit(f"{path}: #[ignore] requires a non-empty reason string")
    return reason


def rust_ignore_reasons(path):
    """Check even files outside the module inventory, excluding comments and string contents."""
    source = path.read_text(encoding="utf-8")
    if "ignore" not in source:
        return
    tokens = [token for token, _ in rust_tokens(source)]
    for index, token in enumerate(tokens):
        if token == "ignore" and tokens[index - 2:index] == ["#", "["]:
            stop = rust_group_end(tokens, index - 1)
            yield rust_ignore_reason(tokens[index + 1:stop], path)


def integration_targets(package):
    tests = package / "tests"
    for path in sorted(tests.glob("*.rs")):
        yield path.stem, path
    for path in sorted(tests.glob("*/main.rs")):
        yield path.parent.name, path


def workspace_test_cases(root):
    """Enumerate test targets without requiring nextest or compiling all features in CI."""
    for package, name, _ in workspace_members(root):
        manifest = package / "Cargo.toml"
        data = tomllib.loads(manifest.read_text(encoding="utf-8")) if manifest.exists() else {}
        name = data.get("package", {}).get("name", name)
        yield from rust_test_cases(package / data.get("lib", {}).get("path", "src/lib.rs"), name)
        for target in data.get("bin", [{"name": name}]):
            path = package / target.get("path", "src/main.rs")
            yield from rust_test_cases(path, name + "::bin/" + target["name"])
        for target, path in integration_targets(package):
            yield from rust_test_cases(path, name + "::" + target)


MEMORY_HEAVY_TESTS = {
    "nara_geometry_gen": {
        "flat_expansion_rejected_before_mutation",
        "mirrored_uv_splits_preserve_full_mesh_on_capacity_error",
        "zero_blend_without_aux_needs_no_storage",
        "excessive_proxy_triangle_count_is_rejected_before_expansion",
        "distinct_signatures_still_pay_for_weld_storage",
    },
    "nara_nav_bake": {
        "large_source_triangle_stream_is_bounded_before_allocation",
        "static_physics_restores_the_input_when_a_later_collider_exceeds_the_limit",
    },
    "nara_nav_bake::integration": {"heightfield_append_rejects_invalid_transforms_and_oversized_grids_atomically"},
    "nara_audio": {"release_reaches_unity_at_192_khz"},
    "nara_audio::integration": {"thousand_prepared_transitions_have_no_accumulated_drift"},
    "nara_video::playback": {"intra_checks_expanded_planes_even_when_chroma_is_shared"},
}


def check_memory_group_priority(profiles, memory_rule, cases):
    # nextest takes the first matching group, with child overrides before inherited ones.
    # Only accept competing rules whose disjointness we can prove using the same
    # line-oriented binary selectors as the GPU checks. Fail closed on broad filters.
    for profile, config in profiles.items():
        for entry in config.get("overrides", []):
            if entry is memory_rule and profile == "default":
                break
            if "test-group" not in entry:
                continue
            reason = f"nextest {profile} override may preempt memory-heavy: {entry}"
            if entry["test-group"] == "memory-heavy" or not entry.get("filter", "").strip():
                raise SystemExit(reason)
            for line in entry["filter"].strip().splitlines():
                if not line.strip():
                    continue
                try:
                    binaries = nextest_rule_binaries(line, cases)
                except SystemExit:
                    raise SystemExit(reason) from None
                for binary in binaries:
                    if any(gpu_rule_matches(line, binary, test) for test in cases.get(binary, ())):
                        raise SystemExit(reason)


def check_nextest_memory_heavy(data, root=Path(".")):
    if data.get("test-groups", {}).get("memory-heavy", {}).get("max-threads") != 2:
        raise SystemExit("nextest memory-heavy must have max-threads = 2")
    # Resolve module paths from Rust so a rename cannot silently disable a limit.
    cases = {}
    for binary, names in MEMORY_HEAVY_TESTS.items():
        package, _, target = binary.partition("::")
        directory = root / "crates" / package
        source = dict(integration_targets(directory)).get(target) if target else directory / "src/lib.rs"
        if source is None:
            raise SystemExit(f"missing memory-heavy target {binary}")
        tests = {test for _, test, *_ in rust_test_cases(source, binary) if test.split("::")[-1] in names}
        missing = names - {test.split("::")[-1] for test in tests}
        if missing:
            raise SystemExit(f"{binary} missing memory-heavy tests: {sorted(missing)}")
        cases[binary] = tests
    expected = {f"(binary_id(={binary}) & test(={test}))" for binary, tests in cases.items() for test in tests}
    overrides = data["profile"]["default"]["overrides"]
    rules = [entry for entry in overrides if entry.get("test-group") == "memory-heavy"]
    if len(rules) != 1 or set(map(str.strip, rules[0].get("filter", "").split("|"))) != expected:
        raise SystemExit("nextest memory-heavy must select exactly the designated stress tests")
    if "platform" in rules[0]:
        raise SystemExit("nextest memory-heavy must apply on every platform")
    check_memory_group_priority(data["profile"], rules[0], cases)


def nextest_group_overrides(profiles, profile):
    """Child overrides take precedence. Other override fields do not assign a group."""
    visited = set()
    while profile:
        if profile in visited:
            raise SystemExit(f"cyclic nextest profile inheritance: {profile}")
        visited.add(profile)
        config = profiles.get(profile, {})
        for entry in config.get("overrides", []):
            if "test-group" in entry:
                yield entry
        profile = config.get("inherits", "default" if profile != "default" else None)


def check_gpu_group_priority(profiles, required):
    """Retire each GPU test on its first unconditional group assignment."""
    for profile, expected in (("default", "gpu"), ("ci", "gpu"), ("ci-sw-gpu", "gpu-sw")):
        pending = defaultdict(set)
        for binary, test in required:
            pending[binary].add(test)
        for entry in nextest_group_overrides(profiles, profile):
            if not pending:
                break
            # The subprocess filter uses spaced ORs on one line as well as regex alternation.
            for line in re.split(r"\s+\|\s+", entry.get("filter", "all()").strip()):
                for binary in nextest_rule_binaries(line, pending):
                    matched = {t for t in pending.get(binary, ()) if gpu_rule_matches(line, binary, t)}
                    if not matched:
                        continue
                    if entry["test-group"] != expected:
                        raise SystemExit(
                            f"nextest {profile}: group '{entry['test-group']}' would preempt "
                            f"{expected} for {binary} {min(matched)}"
                        )
                    if "platform" not in entry:
                        pending[binary] -= matched
                        if not pending[binary]:
                            del pending[binary]


def check_nextest_gpu_coverage(root=Path(".")):
    """Ensure GPU-ignored tests stay bounded by .config/nextest.toml gpu/gpu-sw groups."""
    root = root.resolve()
    nextest_path = root / ".config/nextest.toml"
    data = tomllib.loads(nextest_path.read_text(encoding="utf-8"))
    group_filters = {}
    for profile_name, group_name in (("default", "gpu"), ("ci-sw-gpu", "gpu-sw")):
        overrides = data.get("profile", {}).get(profile_name, {}).get("overrides", [])
        entries = [entry for entry in overrides if entry.get("test-group") == group_name]
        if any("platform" in entry for entry in entries):
            raise SystemExit(f"nextest {group_name} must apply on every platform")
        group_filters[group_name] = "\n".join(entry.get("filter", "") for entry in entries)

    if group_filters["gpu"].strip() != group_filters["gpu-sw"].strip():
        raise SystemExit("nextest gpu and gpu-sw must cover the same tests")

    cases = list(workspace_test_cases(root))
    required = {(binary, test) for binary, tests in CAMERA_GPU_TESTS.items() for test in tests}
    required.update((binary, test) for binary, test, _, gpu, _ in cases if gpu)
    errors = []
    # Fail closed if a new target or module layout escapes the source inventory.
    discovered = Counter(path for _, _, _, gpu, path in cases if gpu)
    for base in ("crates", "src", "tests", "tools"):
        for path in (root / base).rglob("*.rs"):
            if "target" in path.parts:
                continue
            reasons = rust_ignore_reasons(path)
            if sum(bool(GPU_REASON.search(reason)) for reason in reasons) > discovered[path]:
                errors.append(f"{path.relative_to(root)} has GPU #[ignore] tests outside the nextest inventory")

    binaries = {binary for binary, *_ in cases} | set(CAMERA_GPU_TESTS)
    for group, flt in group_filters.items():
        rules = defaultdict(list)
        for line in flt.splitlines():
            if not line.strip():
                continue
            for binary in nextest_rule_binaries(line, binaries):
                rules[binary].append(line)
        for binary, test in sorted(required):
            if not any(gpu_rule_matches(line, binary, test) for line in rules[binary]):
                errors.append(f"{binary} {test} missing from nextest test-group '{group}'")
        for binary, test, ignored, _, _ in cases:
            if (binary, test) not in required and any(
                gpu_rule_matches(line, binary, test) for line in rules[binary]
            ):
                kind = "ignored non-GPU" if ignored else "non-ignored"
                errors.append(f"{binary} {test} is {kind} but trapped in nextest test-group '{group}'")

    if errors:
        raise SystemExit("\n".join(sorted(errors)))
    check_gpu_group_priority(data.get("profile", {}), required)


RETIRED_SPATIAL_SYMBOLS = (
    "Transform2d", "Transform3d", "GlobalTransform2d", "GlobalTransform3d",
    "Spatial3dPlugin", "Spatial3dPass", "Spatial2dPass", "SPATIAL_3D_PLUGIN_ID",
    "SpatialPropagation3d", "SpatialRoots3d", "propagate_spatial_3d", "register_spatial_3d",
    "propagate_dirty_entities_2d", "propagate_dirty_entities_3d", "has_valid_spatial_ancestry_3d",
    "ReadTransforms2d", "ReadTransforms3d", "WriteTransforms2d", "WriteTransforms3d",
    "Transforms2d", "Transforms3d", "SetTransform2d", "SetTransform3d",
    "read_transforms2d", "read_transforms3d", "write_transforms2d", "write_transforms3d",
    "transforms2d", "transforms3d", "set_transform2d", "set_transform3d",
    "PosePostProcessSet::Propagate", "SpatialSet::AfterFixed", "SpatialSet::PostUpdate",
)
RETIRED_SPATIAL_TOKENS = re.compile(
    r"\b(?:nara\.Transform(?:2d|3d)|"
    + "|".join(re.escape(name).replace("::", r"\s*::\s*") for name in RETIRED_SPATIAL_SYMBOLS)
    + r")\b"
)

# Audit the actual input declaration or rejection expression, including its Rust context.
# Each entry authorizes one occurrence. Matching tokens tolerates rustfmt changes and
# prevents a string containing source code from impersonating an approved statement.
_RETIRED_SCHEMAS = (
    '#[schema(crate = "nara_reflect", id = "nara.Transform2d", version = 1)] struct RetiredPlanar',
    '#[schema(crate = "nara_reflect", id = "nara.Transform3d", version = 1)] struct RetiredVolume',
)
RETIRED_SPATIAL_CONTEXTS = {
    "crates/nara_dev_protocol/src/editor_ipc.rs": (
        'for retired_tag in ["set_transform2d", "set_transform3d"] { '
        'value["op"] = json!(retired_tag); '
        'assert!(serde_json::from_value::<ProposalOpWire>(value.clone()).is_err()); }',
    ),
    "crates/nara_cook/src/delivery/product_validation.rs": (
        'const RETIRED_TRACK_COMPONENTS: [&str; 17] = [ "nara.Transform2d", "nara.Transform3d",',
    ),
    "crates/nara_scene/src/cooked/wire.rs": (
        'let retired = ["nara.Transform2d", "nara.Transform3d"].map(|id| (type_hash(id), id));',
    ),
    "crates/nara_scene/tests/integration/cooked.rs": _RETIRED_SCHEMAS,
    "crates/nara_project/tests/integration/cook_spatial.rs": _RETIRED_SCHEMAS,
    "tests/integration/builtin_schema_round_trip/retired_spatial.rs": (
        '#[schema(id = "nara.Transform2d", version = 1)] struct RetiredPlanar',
        '#[schema(id = "nara.Transform3d", version = 1)] struct RetiredVolume',
    ),
    "crates/nara_nav_bake/src/bake/three_d/scene.rs": (
        'let retired = ["nara.Transform2d", "nara.Transform3d"].map(ComponentTypeId::new);',
    ),
    "crates/nara_nav_bake/src/bake/three_d/tests/authored_scene.rs": (
        'fn scene_bake_rejects_retired_parent_poses_before_appending_geometry() { '
        'for id in ["nara.Transform2d", "nara.Transform3d"] {',
    ),
    "crates/nara_nav_bake/src/bake/three_d/tests/authored_scene/cache.rs": (
        'write_scene("nara.Transform2d"); write_prefab("nara.Transform3d");',
        'assert_rejected(room, "nara.Transform2d");',
        'assert_rejected(&prefab_id, "nara.Transform3d");',
        'write_prefab("nara.Transform3d"); assert_rejected(&prefab_id, "nara.Transform3d");',
    ),
}


def retired_literal_spans(relative, source, inputs=RETIRED_SPATIAL_CONTEXTS):
    if relative not in inputs:
        return []
    tokens = list(rust_tokens(source))
    values = [token for token, _ in tokens]
    spans = []
    for context in inputs[relative]:
        expected = [token for token, _ in rust_tokens(context)]
        for start, token in enumerate(values):
            if token != expected[0] or values[start:start + len(expected)] != expected:
                continue
            spans.extend((offset, offset + len(value))
                         for value, offset in tokens[start:start + len(expected)]
                         if rust_string_value(value) is not None)
            break
    return spans


def check_retired_spatial_tokens(root=Path(".")):
    root = Path(root)
    directories = (
        "src", "crates", "tests", "examples", "reference-game", "reference-game-3d", "tools",
        "docs/architecture", "docs/guides",
    )
    files = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *directories],
        cwd=root, encoding="utf-8",
    ).split("\0")
    violations = []
    for relative in sorted(set(files)):
        path = root / relative
        if path.suffix.lower() not in {
            ".rs", ".ron", ".toml", ".json", ".gltf", ".in", ".fret", ".wesl", ".wgsl",
            ".py", ".js", ".mjs", ".ts", ".md",
        }:
            continue
        if not path.is_file():
            continue
        source = path.read_text(encoding="utf-8")
        allowed_strings = retired_literal_spans(relative, source)
        for match in RETIRED_SPATIAL_TOKENS.finditer(source):
            if any(start <= match.start() and match.end() <= end for start, end in allowed_strings):
                continue
            line = source.count("\n", 0, match.start()) + 1
            violations.append(f"{relative}:{line} uses retired spatial token {match.group()}")
    if violations:
        raise SystemExit("\n".join(violations))


RETIRED_CAMERA_SYMBOLS = (
    'Camera2d', 'Camera3d', 'Camera2dSource', 'Camera3dSource',
    'Projection3dSource', 'Projection3d', 'Camera2dPlugin', 'CAMERA_2D_PLUGIN_ID',
    'Camera2dExtractSet', 'Camera3dExtractSet', 'install_camera3d_extraction', 'CameraViews2d',
    'CameraLayers2d', 'CameraShot2d', 'CameraShot3d', 'CameraShotOverride3d',
    'CameraShotOverrides2d', 'CameraShotOverrides3d', 'HydratedCamera2d', 'CameraSourceHydrationSet',
    'CameraPresentationPoses3d', 'CameraBrain2d', 'CameraBrain3d', 'VirtualCamera2d',
    'VirtualCamera3d', 'CameraRig2d', 'CameraRig2dPlugin', 'CameraRig3dPlugin',
    'CAMERA_RIG_2D_PLUGIN_ID', 'CAMERA_RIG_3D_PLUGIN_ID', 'CameraRig3dSet', 'CameraBounds2d',
    'CameraFraming2d', 'CameraShake2d', 'CameraShake3d', 'CameraShake2dState',
    'CameraShake3dState', 'CameraTracking2d', 'CameraControls2d', 'CameraTarget2d',
    'CameraTarget3d', 'CameraTargetGroup2d', 'CameraLens3d', 'LensTrack3d',
    'VirtualCameras2d', 'VirtualCameras3d', 'CameraRig3d',
)
RETIRED_CAMERA_IDS = (
    'nara.camera-2d',
    'nara.camera-rig-2d',
    'nara.render.3d.camera-rig',
)
RETIRED_CAMERA_TOKENS = re.compile(
    r"\b(?:" + "|".join(map(re.escape, RETIRED_CAMERA_SYMBOLS + RETIRED_CAMERA_IDS)) + r")\b", re.ASCII
)

RETIRED_RIG_MODULE = re.compile(
    r"\b(?:mod|use|as)\s+(?:r#)?rig[23]d\b|\b(?:r#)?rig[23]d\s*::|::\s*(?:r#)?rig[23]d\b|"
    r"\buse\s+[\w\s#:,*]*\{[\w\s#:,*{}]*?\brig[23]d\b", re.ASCII
)
BINARY_ASSETS = {".fretb", ".png", ".wav", ".otf", ".ttf", ".glb", ".ogg", ".nm3s", ".opus"}


def retired_feature_uses(source):
    if 'legacy-' not in source or 'cfg' not in source:
        return
    items = list(rust_tokens(source))
    tokens = [token for token, _ in items]
    for index, token in enumerate(tokens):
        if token not in {"cfg", "cfg_attr"}:
            continue
        start = index + 1
        if tokens[start:start + 1] == ["!"]:
            start += 1
        if tokens[start:start + 1] != ["("]:
            continue
        for pos in range(start + 3, rust_group_end(tokens, start)):
            if tokens[pos - 2:pos] == ["feature", "="]:
                feature = rust_string_value(tokens[pos])
                if feature and feature.startswith("legacy-"):
                    yield items[pos][1], feature


# Each context admits only its literal tokens, once, in the specified source.
RETIRED_CAMERA_CONTEXTS = {
    'crates/nara_cook/src/delivery/product_validation.rs': (
        'const RETIRED_TRACK_COMPONENTS: [&str; 17] = [ "nara.Transform2d", "nara.Transform3d", '
        '"nara.Camera2dSource", "nara.Camera3dSource", "nara.Projection3dSource", "nara.Camera2d", '
        '"nara.Camera3d", "nara.CameraBrain2d", "nara.CameraBrain3d", "nara.VirtualCamera2d", '
        '"nara.VirtualCamera3d", "nara.CameraRig2d", "nara.CameraFraming2d", "nara.CameraBounds2d", '
        '"nara.CameraShake2d", "nara.CameraShake3d", "nara.CameraLens3d", ];',
    ),
    'crates/nara_scene/src/cooked/wire.rs': (
        'const RETIRED_CAMERAS: [&str; 15] = [ "nara.Camera2dSource", "nara.Camera3dSource", '
        '"nara.Projection3dSource", "nara.Camera2d", "nara.Camera3d", "nara.CameraBrain2d", '
        '"nara.CameraBrain3d", "nara.VirtualCamera2d", "nara.VirtualCamera3d", "nara.CameraRig2d", '
        '"nara.CameraFraming2d", "nara.CameraBounds2d", "nara.CameraShake2d", "nara.CameraShake3d", '
        '"nara.CameraLens3d", ];',
    ),
    'crates/nara_scene/tests/integration/cooked.rs': (
        'retired!(camera2d_source, "nara.Camera2dSource");',
        'retired!(camera3d_source, "nara.Camera3dSource");',
        'retired!(projection3d_source, "nara.Projection3dSource");',
        'retired!(camera2d, "nara.Camera2d");',
        'retired!(camera3d, "nara.Camera3d");',
        'retired!(camera_brain2d, "nara.CameraBrain2d");',
        'retired!(camera_brain3d, "nara.CameraBrain3d");',
        'retired!(virtual_camera2d, "nara.VirtualCamera2d");',
        'retired!(virtual_camera3d, "nara.VirtualCamera3d");',
        'retired!(camera_rig2d, "nara.CameraRig2d");',
        'retired!(camera_framing2d, "nara.CameraFraming2d");',
        'retired!(camera_bounds2d, "nara.CameraBounds2d");',
        'retired!(camera_shake2d, "nara.CameraShake2d");',
        'retired!(camera_shake3d, "nara.CameraShake3d");',
        'retired!(camera_lens3d, "nara.CameraLens3d");',
        '#[schema(id = "nara.CameraBrain3d", version = 1)] struct Brain {',
    ),
}


def camera_definition_spans(source):
    """Only the three audited Python assignments may declare the retired spellings."""
    expected = {
        "RETIRED_CAMERA_SYMBOLS": RETIRED_CAMERA_SYMBOLS,
        "RETIRED_CAMERA_IDS": RETIRED_CAMERA_IDS,
        "RETIRED_CAMERA_CONTEXTS": RETIRED_CAMERA_CONTEXTS,
    }
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    spans = []
    for node in tree.body:
        if not isinstance(node, ast.Assign) or len(node.targets) != 1:
            continue
        name = getattr(node.targets[0], "id", None)
        if name not in expected:
            continue
        try:
            if ast.literal_eval(node.value) != expected.pop(name):
                continue
        except (ValueError, SyntaxError):
            continue
        for value in ast.walk(node.value):
            if isinstance(value, ast.Constant) and isinstance(value.value, str):
                spans.append(((value.lineno, value.col_offset), (value.end_lineno, value.end_col_offset)))
    # Tokenize adjacent literals separately so even an intervening comment is checked.
    offsets = [0]
    for line in source.splitlines(keepends=True):
        offsets.append(offsets[-1] + len(line))
    return [(offsets[t.start[0] - 1] + t.start[1], offsets[t.end[0] - 1] + t.end[1])
            for t in tokenize.generate_tokens(io.StringIO(source).readline)
            if t.type == tokenize.STRING and any(
                start <= t.start and t.end <= end for start, end in spans)]


RETIRED_MATERIAL_TOKENS = re.compile(
    r"\b(?:StandardMaterial3d|Mesh2dMaterial|Material2dBinding|SpriteMaterialData|"
    r"SpriteMaterialCodecError|SpriteMaterial(?:Asset|Loader)(?:Error)?|SpriteMaterialBindingAsset|"
    r"Material3dShader(?:Asset(?:Error)?|Loader)?|PhysicsMaterial[23]d|MATERIAL_IMPORTER|SHADER_IMPORTER|"
    r"SHADER_EXTENSIONS|WESL_SHADER_IMPORTER)\b|\bNpakEntryKind\s*::\s*(?:Material|Shader)\b|"
    r"(?<![\w.-])nara\.(?:material|shader(?:-wesl)?)(?![\w./-])|(?<!\bNpakEntryKind::)(?<!\bKind::)\b(?P<component>Material3d)\b",
    re.ASCII,
)


# Normalize grouped variants before scanning, keeping original line numbers for diagnostics.
ENTRY_KIND_GROUP = re.compile(r"\bNpakEntryKind\s*::\s*\{([^{}]*)\}")


def qualify_entry_variants(match):
    return re.sub(r"([{,]\s*)(\w+)", r"\1NpakEntryKind::\2", match.group())


def check_retired_material_tokens(root=Path(".")):
    files = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root, encoding="utf-8",
    ).split("\0")
    violations = []
    for relative in sorted(set(files)):
        path = Path(root) / relative
        if (relative.startswith(("vendor/", "repo-ref/")) or not path.is_file()
                or path.suffix.lower() in BINARY_ASSETS):
            continue
        source = path.read_text(encoding="utf-8", errors="replace")
        if relative == "ci/check_boundaries.py":
            source = re.sub(r"(?ms)^RETIRED_MATERIAL_TOKENS = .*?^\)", "", source)
        if relative == "ci/test_check_boundaries.py":
            source = re.sub(r"(?ms)^        retired_materials = \(.+?\)$", "", source, count=1)
        source = ENTRY_KIND_GROUP.sub(qualify_entry_variants, source)
        for match in RETIRED_MATERIAL_TOKENS.finditer(source):
            token = match.group()
            if match["component"] and relative == "crates/nara_asset_core/src/kind.rs" and (
                source[match.start()-6:match.start()] == "Self::" or
                source[match.start()-4:match.end()+1] == f"    {token},"
            ):
                continue
            line = source.count("\n", 0, match.start()) + 1
            violations.append(f"{relative}:{line} uses retired material token {token}")
    if violations:
        raise SystemExit("\n".join(violations))


def check_retired_camera_tokens(root=Path(".")):
    roots = (
        "src", "crates", "tests", "examples", "reference-game", "reference-game-3d", "tools",
        "ci", ".github", "docs/architecture", "docs/guides", "README.md", "Cargo.toml",
    )
    files = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *roots],
        cwd=root, encoding="utf-8",
    ).split("\0")
    violations = []
    for relative in sorted(set(files)):
        path = Path(root) / relative
        if not path.is_file():
            continue
        data = path.read_bytes()
        try:
            source = data.decode("utf-8").replace("\r\n", "\n")
        except UnicodeDecodeError as error:
            if path.suffix.lower() not in BINARY_ASSETS:
                violations.append(f"{relative}: invalid UTF-8 at byte {error.start}")
            continue
        if "\0" in source:
            if path.suffix.lower() not in BINARY_ASSETS:
                violations.append(f"{relative}: NUL byte in text file")
            continue
        for match in RETIRED_RIG_MODULE.finditer(source):
            line = source.count("\n", 0, match.start()) + 1
            violations.append(f"{relative}:{line} uses retired camera module {match.group()}")
        for offset, feature in retired_feature_uses(source):
            line = source.count("\n", 0, offset) + 1
            violations.append(f"{relative}:{line} uses retired feature {feature}")
        matches = list(RETIRED_CAMERA_TOKENS.finditer(source))
        if not matches:
            continue
        spans = (camera_definition_spans(source) if relative == "ci/check_boundaries.py"
                 else retired_literal_spans(relative, source, RETIRED_CAMERA_CONTEXTS))
        for match in matches:
            if not any(a <= match.start() and match.end() <= b for a, b in spans):
                line = source.count("\n", 0, match.start()) + 1
                violations.append(f"{relative}:{line} uses retired camera token {match.group()}")
    if violations:
        raise SystemExit("\n".join(violations))


def check_rust_sources(root=Path(".")):
    source_roots = {source for package, name, source in workspace_members(root)
                    if package.is_relative_to(root / "crates") and name != "nara_core"}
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
        if path.startswith("crates/") and path.endswith(".wgsl") and Path(path).is_file():
            raise SystemExit(
                f"{path} is a raw WGSL shader; author stock shaders as WESL in the owning crate's shaders/ directory"
            )
        file = root / path
        if not path.endswith(".rs") or not file.is_file():
            continue
        source = file.read_text(encoding="utf-8")
        parts = Path(path).parts
        if ("is_symlink" in source and "tests" not in parts and file.name != "tests.rs"
                and (directory := next((p for p in file.parents if p in source_roots), None))):
            tests = rust_test_ranges(read_rust_sources(directory))[file]
            tokens = list(rust_tokens(source))
            for index, (word, offset) in enumerate(tokens):
                if (word == "is_symlink" and index and tokens[index - 1][0] == "."
                        and index + 1 < len(tokens) and tokens[index + 1][0] == "("
                        and not any(start <= offset < end for start, end in tests)):
                    number = source.count("\n", 0, offset) + 1
                    raise SystemExit(f"{path}:{number} use nara_core::fs::{{is_link, is_link_at}} "
                                     "to detect Windows junctions and reparse points")
        for number, line in enumerate(source.splitlines(), 1):
            if not line.lstrip().startswith("//") and prohibited.search(line):
                raise SystemExit(f"{path}:{number} uses a retired pattern: {line.strip()}")


def rust_test_ranges(sources):
    # Match the test-only attributes used in this workspace. Mixed production and test cfgs
    # count as production unless the item itself has a test-only attribute.
    test_item = re.compile(
        r"^[ \t]*#(?P<inner>!)?\[(?:test|cfg\(\s*(?:test|all\(\s*test\b[^]]*\))\s*\))\]"
        r"(?:\s*#\[[^]]*\])*\s*",
        re.MULTILINE,
    )
    non_code = re.compile(
        r'//[^\n]*|/\*.*?\*/|r(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"'
        r"|'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^'\\\n])'",
        re.DOTALL,
    )
    delimiters = re.compile(r"[{}();,\[\]]|(?<=[\w:])<(?![=<])|(?<![-=])>")
    declaration = re.compile(
        r"(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const)\s+)*"
        r"(?:fn|impl|struct|trait|enum|type)\b"
    )
    statement = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?(?:let|use)\b")
    external_module = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")
    test_files = set()
    test_directories = set()
    ranges = {}

    def module_directory(path):
        return path.parent if path.name in ("lib.rs", "main.rs", "mod.rs") else path.with_suffix("")

    for path, source in sources.items():
        # Keep line breaks and offsets while excluding delimiters inside comments and literals.
        syntax = non_code.sub(lambda match: re.sub(r"[^\n]", " ", match[0]), source)
        ranges[path] = []
        for item in test_item.finditer(syntax):
            if item["inner"]:
                test_files.add(path)
                test_directories.add(module_directory(path))
                break
            module = external_module.match(syntax, item.end())
            if module:
                override = re.search(r'#\[path\s*=\s*"([^"]+)"\]', source[item.start():item.end()])
                stem = module_directory(path) / module[1]
                candidates = (path.parent / override[1],) if override else (
                    stem.with_suffix(".rs"), stem / "mod.rs",
                )
                for candidate in candidates:
                    if candidate in sources:
                        test_files.add(candidate)
                        test_directories.add(module_directory(candidate))
                        break

            # Fields, variants, match arms and arguments end at a top-level comma
            # or the enclosing delimiter. Never scan past the parent into another item.
            # Generic arguments and declaration where-clauses can contain commas too.
            is_declaration = declaration.match(syntax, item.end())
            needs_semicolon = statement.match(syntax, item.end())
            depth = angles = 0
            for token in delimiters.finditer(syntax, item.end()):
                symbol = token[0]
                if symbol in "{([":
                    depth += 1
                elif symbol in "})]":
                    if depth == 0:
                        end = token.start()
                        while end > item.end() and source[end - 1].isspace():
                            end -= 1
                        ranges[path].append((item.start(), end))
                        break
                    depth -= 1
                elif depth == 0 and symbol == "<":
                    angles += 1
                elif depth == 0 and symbol == ">" and angles:
                    angles -= 1
                if depth or (needs_semicolon and symbol != ";"):
                    continue
                if symbol in "};" or (symbol == "," and not angles and not is_declaration):
                    ranges[path].append((item.start(), token.end()))
                    break

    for path, source in sources.items():
        if path in test_files or any(parent in test_directories for parent in path.parents):
            ranges[path] = [(0, len(source))]
    return ranges


def rust_test_lines(sources):
    total = 0
    for path, ranges in rust_test_ranges(sources).items():
        source = sources[path]
        lines = set()
        for start, end in ranges:
            first = source.count("\n", 0, start)
            lines.update(range(first, first + len(source[start:end].splitlines())))
        total += len(lines)
    return total


def check_gpu_debug_annotations(root=Path(".")):
    gpu = root / "crates/nara_render_core/src/gpu"
    group_owners = {gpu / "debug.rs", gpu / "timing.rs"}
    pass_owners = {gpu / "descriptor.rs"}
    pass_helpers = {
        "begin_color_pass",
        "begin_raster_pass",
        "begin_depth_pass",
        "begin_depth_pass_with_load",
        "begin_depth_pass_with_writes",
        "dispatch_compute",
        "dispatch_compute_indirect",
    }
    candidates = re.compile(
        r"create_command_encoder|CommandEncoderDescriptor|debug_group|\blabel\s*:|"
        r"begin_(?:render|compute|color|raster|depth)_pass|dispatch_compute"
    )
    gpu_descriptor = re.compile(
        r"(?:BindGroup(?:Layout)?|Buffer(?:Init)?|CommandEncoder|Compute(?:Pass|Pipeline)|Device|"
        r"Pipeline(?:Layout|Cache)|QuerySet|Render(?:Bundle(?:Encoder)?|Pass|Pipeline)|Sampler|"
        r"ShaderModule|Texture(?:View)?|Tlas|Blas)Descriptor"
    )
    for package, _, directory in workspace_members(root):
        if not package.is_relative_to(root / "crates"):
            continue
        sources = read_rust_sources(directory)
        paths = [path for path, source in sources.items() if candidates.search(source)]
        if not paths:
            continue
        tests = rust_test_ranges(sources)
        for path in paths:
            source = sources[path]
            tokens = list(rust_tokens(source))
            words = [word for word, _ in tokens]
            owners = []
            for index, (word, offset) in enumerate(tokens):
                if word == "{":
                    owners.append(words[index - 4:index - 1] == ["wgpu", ":", ":"]
                                  or bool(gpu_descriptor.fullmatch(words[index - 1])))
                    continue
                elif word == "}" and owners:
                    owners.pop()
                    continue
                elif word == "CommandEncoderDescriptor" and words[index + 1:index + 5] == [":", ":", "default", "("]:
                    reason = "default CommandEncoderDescriptor"
                elif word == "create_command_encoder" and words[index + 1:index + 8] == ["(", "&", "Default", ":", ":", "default", "("]:
                    reason = "anonymous command encoder"
                elif (word in ("push_debug_group", "pop_debug_group") and path not in group_owners
                      and words[index - 1] == "." and words[index + 1:index + 2] == ["("]):
                    reason = "raw debug group outside RAII helpers"
                elif (word in ("begin_render_pass", "begin_compute_pass") and path not in pass_owners
                      and words[index + 1:index + 2] == ["("]
                      and (words[index - 3:index] == [".", "encoder", "."]
                           or words[index - 5:index] == [".", "encoder", "(", ")", "."])):
                    reason = "raw .encoder pass outside PassEncoder"
                elif (word in pass_helpers and path not in pass_owners
                      and (index == 0 or words[index - 1] != ".")
                      and words[index + 1:index + 2] == ["("]):
                    depth = 0
                    arg_end = index + 2
                    while arg_end < len(words):
                        tok = words[arg_end]
                        if tok in ("(", "[", "{"):
                            depth += 1
                        elif tok in (")", "]", "}"):
                            if depth == 0:
                                break
                            depth -= 1
                        elif tok == "," and depth == 0:
                            break
                        arg_end += 1
                    first_arg = words[index + 2:arg_end]
                    if first_arg[-2:] == [".", "encoder"] or first_arg[-4:] == [".", "encoder", "(", ")"]:
                        reason = "raw .encoder passed to pass helper instead of PassEncoder"
                    else:
                        continue
                elif (word == "label" and words[index + 1:index + 3] == [":", "None"]
                      and owners and owners[-1]):
                    reason = "unlabeled GPU descriptor"
                else:
                    continue
                if not any(start <= offset < end for start, end in tests[path]):
                    line = source.count("\n", 0, offset) + 1
                    raise SystemExit(f"{path}:{line} uses {reason}")


def read_rust_sources(directory):
    return {path: path.read_text(encoding="utf-8") for path in directory.rglob("*.rs")}


FAULT_ACTIONS = {"test." + name for name in (
    "surface_lost", "device_lost", "application_suspend", "application_resume",
    "audio_interrupted", "audio_resume", "memory_pressure",
)}
FAULT_OWNERS = {
    "crates/nara_dev_protocol/src/session_rpc/run.rs",
    "crates/nara_dev_runtime/src/bindings/faults.rs",
    "crates/nara_project/src/dev_session/catalog/actions.rs",
}


def check_fault_registrations(root=Path(".")):
    for directory in ("src", "crates", "tools", "examples", "reference-game", "reference-game-3d"):
        for path in (root / directory).rglob("*.rs"):
            relative = path.relative_to(root)
            if relative.as_posix() in FAULT_OWNERS or {"tests", "target"} & set(relative.parts):
                continue
            source = path.read_text(encoding="utf-8")
            if 'test' not in source and r'\x' not in source and r'\u' not in source:
                continue
            for token, offset in rust_tokens(source):
                if rust_string_value(token) in FAULT_ACTIONS:
                    line = source.count(chr(10), 0, offset) + 1
                    raise SystemExit(f"{relative}:{line} reserved lifecycle fault outside dev host")


ROOT_SOURCE_LIMIT = 1_500
CRATE_PRODUCTION_WARN = 45_000
CRATE_PRODUCTION_WARN_OVERRIDES = {
    "nara_render_3d": 60_000,
}


def check_source_size(root=Path(".")):
    for directory, name, source_root in workspace_members(root):
        package = directory.relative_to(root)
        source = source_root.relative_to(root)
        limit = ROOT_SOURCE_LIMIT if directory == root else CRATE_PRODUCTION_WARN_OVERRIDES.get(name, CRATE_PRODUCTION_WARN)
        sources = read_rust_sources(root / source)
        total = sum(len(source.splitlines()) for source in sources.values())
        if not package.name:
            print(f"root src: {total:,} Rust lines")
            if total > limit:
                raise SystemExit(f"root src has {total:,} Rust lines, above the {limit:,}-line limit")
            continue
        if name in TOOLING_PACKAGES:
            print(f"{source.as_posix()}: {total:,} Rust lines")
        report_production = name in (
            "nara_render_data", "nara_render_data_3d", "nara_render_2d", *ASSET_CRATES, *EDITOR_CRATES,
            "nara_nav", "nara_nav_bake", "nara_render_3d",
        )
        if total <= limit and not report_production:
            continue
        unit_tests = rust_test_lines(sources)
        production = total - unit_tests
        if report_production:
            print(f"{source.as_posix()}: {production:,} production Rust lines")
        if production <= limit:
            continue
        integration_tests = sum(
            len(source.splitlines()) for source in read_rust_sources(root / package / "tests").values()
        )
        location = source.as_posix() if package.name else "root src"
        print(f"Warning: {location} has {production:,} estimated production Rust lines ({total:,} total), above the {limit:,}-line target")
        print(f"  Estimated {production:,} production and {unit_tests:,} test lines in src/.")
        print(f"  The tests/ directory has {integration_tests:,} additional Rust lines.")


def check_release_files():
    reference = Path("docs/design/editor-reference")
    documents = [Path(name) for name in ("README.md", "STRATEGY.md", "CHANGELOG.md")]
    documents += [path for path in Path("docs").rglob("*.md") if not path.is_relative_to(reference)]
    documents = [path for path in documents if path.is_file()]
    local_path = re.compile(r"(?i)\b[a-z]:[\\/](?!/)|file://|/(?:Users|home)/")
    for document in documents:
        if local_path.search(document.read_text(encoding="utf-8")):
            raise SystemExit(f"{document} contains a machine-local link or path")
    for path in sorted(Path("docs/architecture/adr").glob("ADR-*.md")):
        lines = len(path.read_text(encoding="utf-8").splitlines())
        if path.name.startswith("ADR-001-"):
            print(f"{path.name}: {lines} lines")
        if lines > 150:
            print(f"Warning: {path} has {lines} lines, above the 150-line ADR target")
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


def check_asset_classification(root=Path(".")):
    classifiers = set(root.glob("crates/nara_asset*/src/classification.rs"))
    if classifiers != {root / ASSET_CLASSIFICATION}:
        raise SystemExit(f"Asset suffix rules belong in {ASSET_CLASSIFICATION.as_posix()}")


GAMEPLAY_ADR = Path("docs/architecture/adr/ADR-019-deterministic-gameplay-middleware.md")
GAMEPLAY_DESKTOP = 'cfg(any(target_os = "linux", target_os = "macos", windows))'
GAMEPLAY_FEATURES = {
    "default": [], "serde": ["dep:serde", "nara_core/serde"], "cooked": ["dep:blake3"],
    "authoring": ["serde", "dep:ron"], "cook": ["authoring", "cooked"],
    "runtime": ["cooked", "dep:nara_app", "dep:nara_ecs", "dep:nara_asset", "nara_asset/runtime",
                "nara_asset/cooked-portable", "dep:nara_reflect", "nara_reflect/runtime"],
    "rollback": ["runtime", "nara_reflect/postcard"],
}
GAMEPLAY_BANS = re.compile(
    rf"{SHIPPING_ASSET_BANS.pattern}|{UI_PACKAGE_PATTERN}|{STOCK_NET_BANS.pattern}|"
    r"^(?:wgpu(?:-.*)?|winit|web-sys|nara_(?:window|render_.*|physics.*|world_.*|nav|ai|audio|ui|input|save|narrative))$"
)
# Audited external identities include Hodox 0.4, Krisix 0.3, Dopesheet 0.6, Beluga-core 0.1, wgpu/naga 31.0.1, Fret f9eb5aa54e, offline nara_cook skera/write-fonts, and allocation-counter for host tests.
GAMEPLAY_LOCKS = {
    "Cargo.lock": (830, "e83545336bc5dcfd084dd5d2bcddd72d20e1a575d5ef5a5d93cec6038f38840c"),
    # 2D Cook uses quick-xml 0.43 for Tiled data. Wayland's scanner still requires 0.41.
    "reference-game/Cargo.lock": (541, "4e87e3909ecac0cfa8c9966113ebe6c9e723f8e0f15a0f33ac8899c06b204ddc"),
    "reference-game-3d/Cargo.lock": (560, "22101d57b1bb05f7ad6823fcf6ffb993082d3bcf3da03649f221de8dcd6be08f"),
}


def check_gameplay_manifest(manifest, workspace):
    required = {"workspace": True}
    optional = {"workspace": True, "optional": True}
    deps = dict.fromkeys(("blake3", "nara_app", "nara_asset", "nara_ecs", "nara_reflect", "serde"), optional)
    deps.update(nara_core=required, thiserror=required)
    dev = {"nara_input": {"workspace": True, "features": ["replay"]}, "nara_save": required}
    if (manifest.get("dependencies") != deps or manifest.get("build-dependencies") or
            manifest.get("target") != {GAMEPLAY_DESKTOP: {"dependencies": {"ron": optional}}}):
        raise SystemExit("G1 gameplay production dependencies or desktop RON changed")
    if manifest.get("dev-dependencies") != dev:
        raise SystemExit("G1 gameplay dev dependencies must be input/replay and save only")
    inherited = workspace["workspace"]["dependencies"]
    for name in (*deps, *dev, "ron"):
        spec = inherited.get(name)
        if spec is None or (isinstance(spec, dict) and spec.get("package", name) != name):
            raise SystemExit(f"G1 gameplay inherited dependency remapped: {name}")
    if manifest.get("features") != GAMEPLAY_FEATURES:
        raise SystemExit("G1 gameplay feature matrix changed")
    if ("crates/nara_gameplay" not in workspace["workspace"]["members"] or
            workspace["dependencies"].get("nara_gameplay") != optional or
            workspace["features"].get("gameplay") != ["dep:nara_gameplay", "nara_gameplay/runtime"] or
            inherited.get("nara_gameplay") != {"path": "crates/nara_gameplay", "version": "0.1.0",
                                               "default-features": False}):
        raise SystemExit("G1 root gameplay must be optional and select runtime")
    for profile in ("default", *SHIPPING_PROFILES, *DEV_PROFILES):
        pending, seen = [profile], set()
        while pending:
            feature = pending.pop()
            if feature in seen:
                continue
            seen.add(feature)
            if feature == "gameplay" or "nara_gameplay" in feature:
                raise SystemExit(f"G1 gameplay enabled in {profile}")
            pending.extend(workspace["features"].get(feature, ()))


def check_gameplay_safety(source):
    tokens = [token for token, _ in rust_tokens(source)]
    if tokens[:8] != ["#", "!", "[", "forbid", "(", "unsafe_code", ")", "]"]:
        raise SystemExit("G2 nara_gameplay requires unconditional #![forbid(unsafe_code)]")


def check_gameplay_graphs():
    stock = list(dw10_shipping_profiles())
    for target in ((), WASM_TARGET):
        for nav in ("nav-2d", "nav-3d"):
            stock.append(("-p", "nara", *target, "--no-default-features", "--features", nav))
    for args in stock:
        graph = resolved_features(*args)
        if "nara_gameplay" in graph or "gameplay" in graph.get("nara", ()):
            raise SystemExit(f"G3 gameplay leak into stock profile {args}")

    for target in ((), WASM_TARGET):
        for features in ("", "runtime", "runtime,rollback"):
            flags = ("--features", features) if features else ()
            args = ("-p", "nara_gameplay", *target, "--no-default-features", *flags)
            graph = resolved_features(*args)
            check_dependency_bans("G4 gameplay", graph, GAMEPLAY_BANS, args)
            enabled = graph.get("nara_gameplay", set())
            required = set(features.split(",")) if features else set()
            if ("nara_gameplay" not in graph or not required <= enabled or
                    enabled & {"authoring", "cook", "serde"} or "serde" in graph.get("nara_reflect", ()) or
                    (not features and (enabled or {"nara_asset", "nara_app", "nara_ecs", "nara_reflect"} & graph.keys()))):
                raise SystemExit(f"G4 invalid standalone gameplay selection {args}")
        for profile in ("headless", "full-2d", "full-3d"):
            args = ("-p", "nara", *target, "--no-default-features", "--features", f"{profile},gameplay")
            graph = resolved_features(*args)
            enabled = graph.get("nara_gameplay", set())
            if ("gameplay" not in graph.get("nara", ()) or "runtime" not in enabled or
                    enabled & {"authoring", "cook", "rollback", "serde"}):
                raise SystemExit(f"G4 expected gameplay runtime in {args}")
            allowed = fret_bitmap_png("nara", *args[2:]) if "png" in graph and profile != "headless" else ()
            check_dependency_bans("G4 gameplay", graph, re.compile(shipping_profile_bans(target)[profile]), args, allowed)
            if profile != "headless":
                check_play_graph(graph, ("G4", *args))
                shaders = STOCK_WASM_SHADER_COMPILERS if target == WASM_TARGET else RUNTIME_WESL
                check_dependency_bans("G4 gameplay", resolved_features(*args, edges="normal"), shaders, args)

    for package in ("nara_cook", "nara_project", "nara_cli"):
        check_gameplay_tool_graph(package)
        if package == "nara_cook":
            for profile in ("delivery", "2d", "3d", "schema-2d", "schema-3d", "2d,gameplay", "3d,gameplay"):
                check_gameplay_tool_graph(package, "--no-default-features", "--features", profile)
        else:
            check_gameplay_tool_graph(package, "--features", "gameplay")
            check_gameplay_tool_graph(package, "--no-default-features", "--features", "gameplay")


def check_gameplay_tool_graph(package, *flags):
    graph = resolved_features("-p", package, *flags)
    enabled = graph.get("nara_gameplay", set())
    if flags and "gameplay" in flags[-1].split(","):
        if "cook" not in enabled or "runtime" in enabled:
            raise SystemExit(f"G5 {package} {flags} requires gameplay/cook without runtime")
    elif "nara_gameplay" in graph or "gameplay" in graph.get(package, ()):
        raise SystemExit(f"G5 gameplay leak into {package} {flags}")


def check_gameplay_sources(root=Path(".")):
    def compact(path):
        return "".join(token for token, _ in rust_tokens((root / path).read_text(encoding="utf-8")))

    kind = compact(ASSET_CLASSIFICATION.with_name("kind.rs"))
    for arm in (
        "Self::Gameplay=>38,",
        "38=>Some(Self::Gameplay),",
        'Self::Gameplay=>"gameplay",',
        '"gameplay"=>Self::Gameplay,',
        "Self::ComputeShader=>40,",
        "40=>Some(Self::ComputeShader),",
        'Self::ComputeShader=>"compute_shader",',
        '"compute_shader"=>Self::ComputeShader,',
        "Self::Spine2d=>41,",
        "41=>Some(Self::Spine2d),",
        'Self::Spine2d=>"spine2d",',
        '"spine2d"=>Self::Spine2d,',
    ):
        if kind.count(arm) != 1:
            raise SystemExit(f"G6 built-in kind missing or duplicated: {arm}")
    decoder = kind.partition("fnfrom_wire(")[2].partition("}")[0]
    arms = decoder.partition("matchtag{")[2].removesuffix(",").split(",")
    tags = [int(match[1]) for arm in arms if (match := re.fullmatch(r"(\d+)=>Some\(Self::\w+\)", arm))]
    custom = "iftag&CUSTOM_TAG_BIT!=0{Some(Self::Custom(tag))}else{None}"
    expected_tags = [*range(1, 39), 40, 41]
    if (sorted(tags) != expected_tags or "38=>Some(Self::Gameplay)" not in arms or
            "40=>Some(Self::ComputeShader)" not in arms or
            "41=>Some(Self::Spine2d)" not in arms or
            len(arms) != len(tags) + 1 or arms[-1] != "_=>Self::custom_raw(tag)" or
            any(kind.count(f"=>{tag},") != 1 for tag in (38, 40, 41)) or
            "constCUSTOM_TAG_BIT:u64=1u64<<63;" not in kind or custom not in kind):
        raise SystemExit("G6 built-in tags must be 1..38, 40 and 41 with 39 reserved")
    rules = compact(ASSET_CLASSIFICATION).partition("suffix_table!{importers{")[2]
    expected = ('GAMEPLAY_IMPORTER="nara.gameplay",GAMEPLAY_EXTENSIONS=&["gameplay.ron"],'
                'Imported(Gameplay),RequireCooked;')
    if (rules.partition("}")[0].count(expected) != 1 or rules.lower().count('"gameplay.ron"') != 1 or
            rules.count('"nara.gameplay"') != 1):
        raise SystemExit("G6 expected one cooked .gameplay.ron suffix")
    adr = root / GAMEPLAY_ADR
    if not adr.is_file() or not 1 <= len(adr.read_text(encoding="utf-8").splitlines()) <= 150:
        raise SystemExit("G6 ADR-019 must exist and contain at most 150 lines")
    check_dw10_frozen_sources(root)
    digest = hashlib.sha256()
    for path in sorted((root / "src").rglob("*"), key=lambda p: p.as_posix()):
        if path.is_file():
            digest.update(path.relative_to(root).as_posix().encode() + b"\0")
            digest.update(path.read_bytes().replace(b"\r\n", b"\n") + b"\0")
    # Freeze the root facade including the GridMap3d adapters, gameplay, and UI prelude exports.
    if digest.hexdigest() != "380f2053afaf5af232bb37764349b094075a3b1ee8f4e68be1d7e31be43b5bd4":
        raise SystemExit("G6 frozen root src changed")


def check_gameplay_lock(path, entries):
    wgpu = [(p["version"], p.get("source")) for p in entries if p["name"] == "wgpu"]
    if wgpu != [("31.0.1", REGISTRY_SOURCE)]:
        raise SystemExit(f"G7 {path} must resolve one crates.io wgpu 31.0.1")
    keys = ("name", "version", "source", "checksum")
    ids = {tuple(p.get(k) for k in keys) for p in entries if "source" in p}
    encoded = json.dumps(sorted(ids, key=lambda row: (*row[:3], row[3] or "")), separators=(",", ":"))
    if (len(ids), hashlib.sha256(encoded.encode()).hexdigest()) != GAMEPLAY_LOCKS[path]:
        raise SystemExit(f"G7 external package identities changed in {path} ({len(ids)} packages)")


def check_gameplay_boundaries(root=Path(".")):
    crate = root / "crates/nara_gameplay"
    manifest = tomllib.loads((crate / "Cargo.toml").read_text(encoding="utf-8"))
    check_gameplay_manifest(manifest, tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8")))
    library = crate / manifest.get("lib", {}).get("path", "src/lib.rs")
    check_gameplay_safety(library.read_text(encoding="utf-8"))
    check_gameplay_sources(root)
    for path in LOCKFILES:
        check_gameplay_lock(path, tomllib.loads((root / path).read_text(encoding="utf-8"))["package"])
    check_gameplay_graphs()


def check_linux_audio():
    target = ("--target", "x86_64-unknown-linux-gnu", "--no-default-features")
    for profile in ("audio-device", "full-2d", "full-3d"):
        portable = packages("-p", "nara", *target, "--features", profile)
        if not {"nara_audio", "cpal", "alsa"} <= portable:
            raise SystemExit(f"Linux {profile} must enable CPAL with ALSA")
        if any(name == "pipewire" or name.startswith("pipewire-") for name in portable):
            raise SystemExit(f"Linux {profile} must work without PipeWire")
    pipewire = packages("-p", "nara", *target, "--features", "audio-pipewire")
    if not {"nara_audio", "alsa", "pipewire"} <= pipewire:
        raise SystemExit("Linux audio-pipewire must include PipeWire and its ALSA fallback")


def check_wgsl_storage_texture_params(root=Path(".")):
    """Reject `texture_storage_*` in WGSL/WESL function parameter lists.

    naga 30.0.2's MSL writer passes `StorageAccess::empty()` for function
    parameter types and hits `unreachable!()` on Apple Silicon Metal.
    """
    root = root.resolve()
    block_comment = re.compile(r"/\*.*?\*/", re.S)
    line_comment = re.compile(r"//[^\n]*")
    fn_sig = re.compile(r"\bfn\s+([A-Za-z_]\w*)\s*\(([^)]*)\)", re.S)
    offenders = []
    for base in ("crates", "examples"):
        base_dir = root / base
        if not base_dir.is_dir():
            continue
        for ext in ("*.wesl", "*.wgsl"):
            for path in sorted(base_dir.rglob(ext)):
                if "target" in path.parts:
                    continue
                cleaned = line_comment.sub("", block_comment.sub("", path.read_text(encoding="utf-8")))
                for match in fn_sig.finditer(cleaned):
                    if "texture_storage_" in match.group(2):
                        offenders.append(
                            f"{path.relative_to(root)}: fn {match.group(1)}(...) passes texture_storage_* parameter"
                        )
    if offenders:
        raise SystemExit(
            "WGSL/WESL storage-texture function parameters crash naga 30.0.2 MSL writer:\n"
            + "\n".join(offenders)
        )


def main(argv=None):
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--skip-webgpu-tests", action="store_true",
                        help="Skip the WebGPU shader unit-test build and run")
    args = parser.parse_args(argv)
    check_retired_spatial_tokens()
    check_retired_camera_tokens()
    check_retired_material_tokens()
    check_asset_classification()
    check_workspace_manifests()
    check_temporal_boundaries()
    check_dw10_workspace_manifests()
    check_dw10_frozen_sources()
    check_gameplay_boundaries()
    check_dw10_core_isolation()
    check_dw10_video_web_targets()
    check_dw10_profiler_features()
    for options in dw10_shipping_profiles():
        check_dw10_shipping_licenses(options)
        check_dw10_shipping_graph(resolved_features(*options), options)
    check_workspace_dag_health()
    check_packaging_escapes()
    check_fault_registrations()
    check_nextest_memory_heavy(tomllib.loads(Path(".config/nextest.toml").read_text(encoding="utf-8")))
    check_nextest_gpu_coverage()
    check_dependencies(
        "nara", re.compile(r"^(wgpu|nara_(render_host|render_3d|cook|editor_core|video_render|ui))$"),
        edges="normal,build,dev",
    )
    check_core_dependency_boundaries()
    check_asset_watch_boundaries()
    check_narrative_boundaries()
    check_network_boundaries()
    check_spine2d_boundaries()
    check_tooling_boundaries()
    check_dev_session_profiles()
    check_navigation_boundaries()
    check_ai_boundaries()
    check_physics_backend_isolation()
    check_headless_physics_2d()
    check_headless_3d_simulation()
    check_camera_and_picking_boundaries()
    check_vfx_3d_runtime()
    check_sprite_3d_boundaries()
    check_gridmap_3d_boundaries()
    check_gridmap_3d_bridge_boundaries()
    check_pbr_ownership()
    check_wgsl_storage_texture_params()
    check_graph_authoring_boundaries()
    if not args.skip_webgpu_tests:
        check_webgpu_binding_budgets()
    check_dev_2d()
    check_dev_3d()
    wasm = ("--target", "wasm32-unknown-unknown")
    for target in ((), wasm):
        check_runtime_wesl("nara", *target)
        check_dependencies("nara_sprite_anim", re.compile(rf"{SPRITE_ANIM_BANS.pattern}|^ron$"), *target,
                           "--no-default-features", "--features", "scene")
        check_dependencies("nara_animation", re.compile(r"^(?:ron|spade)$"), *target,
                           "--no-default-features", "--features", "runtime")
        check_dependencies("nara_scene", re.compile(r"^(?:nara_animation|spade)$"), *target,
                           "--all-features")
        for profile, forbidden in shipping_profile_bans(target).items():
            options = (*target, "--no-default-features", "--features", profile)
            if profile in SHIPPING_PROFILES:
                check_shipping_profile_selection(profile, re.compile(forbidden), *target)
            else:
                check_dependencies("nara", re.compile(forbidden), *options)
                check_play_features("-p", "nara", *options)
            if profile in ("full-2d", "full-3d"):
                check_game_ui("nara", *options)
            if target == wasm and profile in ("full-2d", "full-3d"):
                check_stock_wasm_shader_compilers(profile)
            elif profile in SHIPPING_PROFILES:
                check_runtime_wesl("nara", *options)
    for profile in ("full-2d", "full-3d"):
        navigation = packages("-p", "nara", "--no-default-features", "--features", profile, edges="normal")
        if "nara_nav" not in navigation:
            raise SystemExit(f"{profile} must include cooked navigation")
        if profile == "full-3d" and "nara_world_3d" not in navigation:
            raise SystemExit("full-3d must include nara_world_3d")
    for game in ("reference-game", "reference-game-3d"):
        check_reference_game_profiles(game)
    check_dependencies(
        "nara", re.compile(rf"{SHIPPING_BANS.pattern}|{RUNTIME_WESL.pattern}"),
        "--no-default-features", "--features", "desktop-winit,debug-hud,audio-device,gamepad", edges="normal",
    )
    check_dependencies("nara", re.compile(rf"{DEPENDENCY_BANS.pattern}|ctrlc$"), "--all-features", "--target", "all")
    for features in ("desktop-winit,render-3d", "desktop-winit,render-wgpu"):
        check_dependencies(
            "nara", re.compile(rf"^(?:nara_render_2d|nara_ui|{NATIVE_DEVICES})$"),
            "--no-default-features", "--features", features,
        )
    check_dependencies(
        "nara", re.compile(r"^nara_input$"),
        "--no-default-features", "--features", "render-3d", required=("nara_vfx_3d",),
    )
    check_dependencies(
        "nara_render_3d", re.compile(r"^(nara_input|nara_physics3d|nara_camera_rig|nara_picking)$"),
        "--all-features", "--target", "all",
    )
    check_dependencies(
        "nara", SHIPPING_BANS,
        "--no-default-features", "--features",
        "physics-2d,audio-device,presentation-2d,presentation-ui,desktop-winit,render-wgpu",
    )
    check_dependencies(
        "nara", SHIPPING_ASSET_BANS,
        "--no-default-features", "--features", "desktop-winit,render-3d,scene-cooked",
    )
    check_dependencies(
        "nara-reference-game", SHIPPING_BANS, "--manifest-path", "reference-game/Cargo.toml",
        "--features", "desktop",
    )
    check_fret_authoring()
    check_ui_inspect_and_capture_boundaries()
    check_dependencies(
        "nara", re.compile(r"^(?:nara_audio|kira|symphonia(?:-.*)?)$"),
        "--no-default-features", "--features", "presentation-ui", *wasm, edges="normal",
        required=("nara_ui",),
    )
    check_dependencies(
        "nara_ui", re.compile(rf"{SHIPPING_BANS.pattern}|^nara_render_data_3d$"),
        "--no-default-features", "--features", "runtime", "--target", "all",
    )
    check_dependencies("nara_sprite_anim", SPRITE_ANIM_BANS, "--all-features", "--target", "all")
    for proc_crate in ("nara_texture_gen", "nara_geometry_gen"):
        check_dependencies(
            proc_crate, re.compile(r"^nara_asset$"), "--no-default-features", "--target", "all",
            required=("nara_asset_formats",),
        )
        check_dependencies(
            proc_crate,
            re.compile(rf"{SHIPPING_BANS.pattern}|^(?:wgpu|winit|nara_window|nara_audio|nara_ui|nara_render_core|nara_render_2d|nara_render_3d|nara_render_data_3d|{NATIVE_DEVICES})$"),
            "--all-features",
            "--target",
            "all",
        )
    check_dependencies("nara_cook", re.compile(r"^jagua-rs$"), "--all-features", "--target", "all")
    check_dependencies("nara_animation", re.compile(r"^(?:wgpu|winit|nara_render_data|nara_render_data_3d)$"), "--all-features", "--target", "all")
    check_dependencies("nara_scene_data", re.compile(r"^(?:nara_animation|spade|wgpu|winit)$"), "--all-features", "--target", "all")
    check_dependencies("nara_shader_build", re.compile(r"^(?:wgpu|winit|nara_ecs|bevy_ecs)$"), "--all-features")
    check_dependencies("nara_import_baozi", re.compile(rf"{EDITOR_PACKAGE_PATTERN}|^(?:wgpu|winit)$"))
    check_dependencies(
        "nara_render_data",
        re.compile(
            rf"{SHIPPING_BANS.pattern}|^(?:wgpu|winit|nara_window|nara_audio|nara_ui|nara_render_core|nara_render_2d|nara_render_3d|nara_render_data_3d|{NATIVE_DEVICES})$"
        ),
        "--all-features",
        "--target",
        "all",
    )
    check_dependencies(
        "nara_render_data_3d",
        re.compile(
            rf"{SHIPPING_BANS.pattern}|^(?:wgpu|winit|nara_window|nara_audio|nara_ui|nara_render_core|nara_render_2d|nara_render_3d|{NATIVE_DEVICES})$"
        ),
        "--all-features",
        "--target",
        "all",
    )
    check_renderer_boundaries()
    check_render_core_host_isolation()
    check_headless_editor_boundaries()
    check_editor_viewport_wgpu_boundaries()
    check_dependencies(
        "nara_editor_gizmo",
        re.compile(rf"{EDITOR_PACKAGE_PATTERN}|(?:winit|dockspace|fret[-_]host|fret[-_]ui[-_]assets)(?:[-_]|$)"),
        "--all-features",
    )
    check_dependencies(
        "nara_editor",
        re.compile(r"(?:open[-_]gpui|gpui|dear[-_]imgui)(?:[-_]|$)"),
        "--all-features",
        required=("fret-host", "fret-dockspace", "fret-ui-assets", "dockspace"),
    )
    editor_packages = re.compile(EDITOR_PACKAGE_PATTERN)
    for directory, _, _ in workspace_members(Path(".")):
        if not directory.is_relative_to(Path("crates")):
            continue
        manifest = directory / "Cargo.toml"
        with manifest.open("rb") as stream:
            package = tomllib.load(stream)["package"]["name"]
        if not editor_packages.match(package) and package not in (*TOOLING_PACKAGES, "nara_import_baozi"):
            check_dependencies(package, DEPENDENCY_BANS, "--all-features", "--target", "all")
    check_locked_versions()
    check_fret_adr()
    check_rust_sources()
    check_gpu_debug_annotations()
    check_source_size()
    check_release_files()
    check_linux_audio()
    first_game = Path("examples/first_game.rs")
    lines = len(first_game.read_text(encoding="utf-8").splitlines())
    if lines > 100:
        raise SystemExit(f"{first_game} has {lines} lines, above the 100-line limit")
    print("Dependency and source boundaries passed.")


if __name__ == "__main__":
    main()
