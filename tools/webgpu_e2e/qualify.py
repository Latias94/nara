"""Build, export, and qualify the WebGPU delivery fixtures using the real Nara CLI."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time


HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
FIXTURES = HERE / "fixtures"
TOOLCHAIN = "1.100.0"
CARGO = ["cargo", f"+{TOOLCHAIN}"]
LIVE = ("dw5_wt", "dw5_ws_fallback")
SCENARIOS = ("first_game", "multi_wasm", "waves_10b_10e", "wave11", "font_phase0", *LIVE)


def run(command, cwd, env):
    subprocess.run([str(arg) for arg in command], cwd=cwd, env=env, check=True)


def companion_wasm() -> bytes:
    # Two functions with no imports: add(i32, i32) and magic() -> 0x4E415241.
    return bytes.fromhex(
        "00 61 73 6d 01 00 00 00 "  # Header
        "01 0b 02 60 02 7f 7f 01 7f 60 00 01 7f "  # Types
        "03 03 02 00 01 "  # Functions
        "07 0f 02 03 61 64 64 00 00 05 6d 61 67 69 63 00 01 "  # Exports
        "0a 12 02 07 00 20 00 20 01 6a 0b 08 00 41 c1 a4 85 f2 04 0b"
    )


def live_dependencies(browser):
    crates = ["nara_net", "nara_input", "nara_app", "nara_ecs"]
    if browser:
        crates.append("nara_net_web")
    features = ["rollback"] if browser else ["rollback", "ws", "webtransport"]
    deps = ['serde_json = "1"', 'serde = { version = "1", features = ["derive"] }']
    for crate in crates:
        path = json.dumps((REPO / "crates" / crate).as_posix(), ensure_ascii=False)
        options = f", features = {json.dumps(features)}" if crate == "nara_net" else ""
        deps.append(f"{crate} = {{ path = {path}{options} }}")
    return "\n".join(deps) + "\n"


def generate_project(project: Path, scenario: str):
    is_3d = scenario in ("waves_10b_10e", "wave11", "font_phase0")
    shutil.copytree(FIXTURES / "common", project)
    fixture = "dw5_live" if scenario in LIVE else scenario if is_3d else "first_game"
    shutil.copytree(FIXTURES / fixture, project, dirs_exist_ok=True)
    manifest = project / "Cargo.toml.in"
    profiles = ["full-3d" if is_3d else "full-2d"]
    if scenario == "wave11":
        profiles.append("render-2d")
    extra_dependencies = ""
    if scenario in LIVE:
        profiles.extend(["net-rollback", "net-browser"])
        extra_dependencies = '\n[target.\'cfg(target_arch = "wasm32")\'.dependencies]\n' + live_dependencies(True)
        shutil.copy2(REPO / "examples/assets/pickup.wav", project / "src")
    if is_3d:
        extra_dependencies = (
            '\n[target.\'cfg(target_arch = "wasm32")\'.dependencies]\n'
            'js-sys = "0.3"\n'
            'web-sys = { version = "0.3", features = ["Document", "HtmlCanvasElement", "Window"] }\n'
        )
    if scenario == "font_phase0":
        ui = REPO / "crates/nara_ui"
        extra_dependencies += (
            "\n[build-dependencies]\n"
            f'nara_ui = {{ path = {json.dumps(ui.as_posix(), ensure_ascii=False)}, features = ["fret-source"] }}\n'
        )
        for region in ("SC", "JP"):
            shutil.copy2(REPO / f"reference-game/assets/fonts/NotoSans{region}-Callsign.otf", project / "src")
        shutil.copy2(ui / "assets/FiraSans-Regular.ttf", project / "src")
        for face in ("JetBrainsMonoVariable.ttf", "InterVariable.ttf"):
            shutil.copy2(ui / "assets/fret-ui-app/fonts" / face, project / "src")
    if scenario == "waves_10b_10e":
        render_frame = json.dumps((REPO / "crates/nara_render_frame").as_posix(), ensure_ascii=False)
        extra_dependencies += (
            "\n[build-dependencies]\n"
            f'nara_render_frame = {{ path = {render_frame}, features = ["material", "shader-reflect"] }}\n'
        )
    (project / "Cargo.toml").write_text(
        manifest.read_text(encoding="utf-8")
        .replace("@PACKAGE@", f"nara-webgpu-{scenario.replace('_', '-')}")
        .replace("@NARA@", json.dumps(REPO.as_posix(), ensure_ascii=False))
        .replace("@WINIT@", json.dumps((REPO / "vendor/winit").as_posix(), ensure_ascii=False))
        .replace("@PROFILE_FEATURES@", ", ".join(map(json.dumps, profiles)))
        + extra_dependencies,
        encoding="utf-8",
    )
    manifest.unlink()
    shutil.copy2(REPO / "Cargo.lock", project / "Cargo.lock")

    if not is_3d and scenario not in LIVE:
        source = project / "src"
        shutil.copy2(REPO / "examples/first_game.rs", source)
        shutil.copy2(REPO / "examples/first_game.fret", source)
        shutil.copy2(REPO / "examples/first_game.fretb", source)
        (source / "assets").mkdir()
        shutil.copy2(REPO / "examples/assets/pickup.wav", source / "assets")

    if scenario == "multi_wasm":
        shutil.copytree(FIXTURES / "multi_wasm", project, dirs_exist_ok=True)
        with (project / "nara.toml").open("a", encoding="utf-8") as manifest_file:
            manifest_file.write('web_static_dir = "web_static"\n'
                                'web_boot_module = "scripts/guest_boot.js"\n')
        companion = project / "web_static/wasm/companion.wasm"
        companion.parent.mkdir()
        companion.write_bytes(companion_wasm())


def build_host(workspace, env):
    project = workspace / "dw5_host"
    shutil.copytree(FIXTURES / "dw5_host", project)
    shutil.copy2(FIXTURES / "dw5_live/src/arena.rs", project / "src")
    shutil.copy2(REPO / "Cargo.lock", project)
    (project / "Cargo.toml").write_text(
        (project / "Cargo.toml.in").read_text(encoding="utf-8") + live_dependencies(False),
        encoding="utf-8",
    )
    run([*CARGO, "build", "--bin", "dw5_host"], project, env)
    return Path(env["CARGO_TARGET_DIR"]) / "debug" / ("dw5_host.exe" if os.name == "nt" else "dw5_host")


def qualify(scenario, workspace, artifacts, cli, env, browser, host=None):
    project = workspace / scenario
    exported = workspace / f"{scenario}-export"
    screenshot = artifacts / f"webgpu_{scenario}.png"
    report = screenshot.with_suffix(".json")
    generate_project(project, scenario)
    # Replace the workspace's root package set with the standalone fixture, retaining its pins.
    tree = [*CARGO, "tree", "--target", "wasm32-unknown-unknown", "--prefix", "none"]
    for extra in ([], ["--locked"]):
        subprocess.run(tree + extra, cwd=project, env=env, stdout=subprocess.DEVNULL, check=True)
    lockfile = project / "Cargo.lock"
    resolved = lockfile.read_bytes()
    run([cli, "export", "--project", project, "--target", "web", "--out", exported, "--trusted"], REPO, env)
    if lockfile.read_bytes() != resolved:
        raise RuntimeError("Web export changed the fixture's resolved Cargo.lock")

    command = ["node", HERE / "browser_cdp.mjs", "--dir", exported, "--scenario", scenario,
               "--screenshot", screenshot, "--report", report, "--scratch-dir", workspace]
    if browser:
        command.extend(["--browser", browser])
    if scenario in LIVE:
        command.extend(["--host", host])
    run(command, REPO, env)


def remove_tree(path: Path):
    for attempt in range(12):
        try:
            shutil.rmtree(path)
            return
        except FileNotFoundError:
            return
        except PermissionError as error:
            if attempt == 11:
                print(
                    f"Warning: could not remove scratch directory {path}: {error}",
                    file=sys.stderr,
                    flush=True,
                )
                return
            time.sleep(0.25)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scenarios", default="all", help=f"all or a comma-separated list of {', '.join(SCENARIOS)}")
    parser.add_argument("--artifacts-dir", type=Path, required=True)
    parser.add_argument("--scratch-dir", type=Path, required=True)
    parser.add_argument("--keep-scratch", action="store_true")
    parser.add_argument("--browser", help="browser executable path or name on PATH")
    parser.add_argument("--run-label", help="prefix for this run's artifact directory")
    args = parser.parse_args()
    scenarios = SCENARIOS if args.scenarios == "all" else tuple(dict.fromkeys(args.scenarios.split(",")))
    if any(scenario not in SCENARIOS for scenario in scenarios):
        parser.error("unknown scenario in --scenarios")

    if args.run_label is not None and not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,47}", args.run_label):
        parser.error("--run-label must be 1–48 letters, digits, hyphens, or underscores and start with a letter or digit")
    browser = args.browser or os.environ.get("NARA_WEBGPU_BROWSER")
    browser_name = Path(browser).stem if browser else "auto"
    slug = re.sub(r"[^a-z0-9_-]+", "-", browser_name.lower()).strip("-_")[:48]
    run_label = args.run_label or slug or "auto"
    args.artifacts_dir = args.artifacts_dir.resolve()
    args.scratch_dir = args.scratch_dir.resolve()
    args.artifacts_dir.mkdir(parents=True, exist_ok=True)
    args.scratch_dir.mkdir(parents=True, exist_ok=True)
    artifacts = Path(tempfile.mkdtemp(prefix=f"{run_label}-", dir=args.artifacts_dir))
    print(f"WebGPU artifacts in {artifacts}", flush=True)
    workspace = Path(tempfile.mkdtemp(prefix="webgpu-", dir=args.scratch_dir))
    env = os.environ.copy()
    env.update(RUSTUP_TOOLCHAIN=TOOLCHAIN, CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0",
               TMP=str(workspace), TEMP=str(workspace), TMPDIR=str(workspace))
    env.setdefault("CARGO_INCREMENTAL", "0")
    host_target = Path(env.get("CARGO_TARGET_DIR") or args.scratch_dir / "cli-target").resolve()
    web_target = Path(env.get("NARA_WEBGPU_E2E_TARGET_DIR") or args.scratch_dir / "web-target").resolve()

    failures = []
    try:
        env["CARGO_TARGET_DIR"] = str(host_target)
        run([*CARGO, "build", "--locked", "-p", "nara_cli", "--bin", "nara"], REPO, env)
        cli = host_target / "debug" / ("nara.exe" if os.name == "nt" else "nara")
        host = build_host(workspace, env) if any(s in LIVE for s in scenarios) else None
        env["CARGO_TARGET_DIR"] = str(web_target)
        for scenario in scenarios:
            print(f"\n=== {scenario} ===", flush=True)
            try:
                qualify(scenario, workspace, artifacts, cli, env, browser, host)
            except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
                failures.append(scenario)
                print(f"FAIL {scenario}: {error}", file=sys.stderr, flush=True)
        print(f"{len(scenarios) - len(failures)}/{len(scenarios)} scenarios passed", flush=True)
    finally:
        if args.keep_scratch:
            print(f"Projects and exports: {workspace}", flush=True)
        else:
            resolved = workspace.resolve()
            if resolved.parent == args.scratch_dir:
                remove_tree(resolved)
    return bool(failures)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
