# Nara

Nara is an open-source game engine written in Rust. Its game runtime is exercised by the
Night Relay 2D reference game and the Relay Vault 3D reference game. APIs and project formats
are still evolving.

Rust is the complete first-party game-authoring language, with `bevy_ecs` as the simulation substrate.
The v2 refactor develops the standalone game runtime and desktop editor as separate products.
See the [strategy](STRATEGY.md), [architecture](docs/architecture/overview.md), and
[v2 master plan](docs/plans/v2-refactor-master-plan.md).

## Current Product Slice

- `App`, `DefaultPlugins`, deterministic fixed stepping, and a native Winit runner;
- ECS hierarchy, transform propagation, typed input, 2D physics, and audio;
- code-first worlds, compact RON scenes and prefabs, and typed assets with UUID sidecars;
- a headless project CLI for project creation, Schema discovery, supervised Play, Cook, and Export;
- a deterministic 2D reference game with sprites, input, HUD, and headless and desktop entry points;
- a 3D reference game with a cooked skinned model, deterministic physics, spatial audio, and HDR;
- a native editor with a shared WGPU Scene View, dockable panels, Schema editing, and external Play.

## Requirements

- Rust 1.95 or newer
- `cargo-nextest` 0.9.138 for the documented test workflow
- A WGPU-capable adapter for desktop rendering. The Windows probes cover Direct3D 12 and Vulkan.

## Feature profiles

Choose a profile with `--no-default-features --features <profile>` when building a game.

| Profile | Capabilities |
| --- | --- |
| `headless` | App, ECS, assets, scenes, fixed input, and replay |
| `2d` | 2D runtime, Rapier 2D, sprites, tiles, and WGPU rendering |
| `3d` | 3D runtime, Rapier 3D, cameras, and WGPU PBR rendering |
| `full-2d` | 2D profile, Winit, game HUD, cooked scenes, replay, desktop audio, and gamepad APIs |
| `full-3d` | 3D profile, Winit, game HUD, cooked scenes, replay, desktop audio, and gamepad APIs |

Use `nara::prelude::*` for common game types. The renderer modules are `nara::render2d` and
`nara::render3d`. Use `nara::render_core` for shared frame types and `nara::render_wgpu` for
GPU hosting. For a browser-compatible core library, check `runtime-core` or `headless` on
`wasm32-unknown-unknown`.

## Build And Test

Run the root workspace checks:

```text
cargo check --workspace --locked
cargo nextest run --locked
```

Run the headless reference game:

```text
cargo run --manifest-path reference-game/Cargo.toml --locked --features simulation --bin headless
```

Run the desktop reference game:

```text
cargo run --manifest-path reference-game/Cargo.toml --locked --features desktop --bin game
```

See [`reference-game/README.md`](reference-game/README.md) for the gameplay controls and project layout.

Cook and run the 3D reference game from the repository root.

```text
cargo run --locked -p nara_project --features baozi-importer -- cook reference-game-3d --trusted
cargo run --locked --manifest-path reference-game-3d/Cargo.toml
```

See the [Relay Vault guide](reference-game-3d/README.md) for controls, standalone export, and the
GPU, audio, and deterministic replay probes.

Follow the [native editor guide](docs/guides/native-editor.md) to open Night Relay, edit its authored
scene, and play the current edit using a sibling Open-GPUI checkout.

The [short code-first game](examples/first_game.rs) demonstrates movement, sprite animation, a
tilemap, collision, sound, and a HUD. Run it with the features below.

```text
cargo run --locked --example first_game --no-default-features --features full-2d
```

The [platformer demo](examples/platformer_demo.rs) uses merged tile colliders, a slope, and one-way
platforms. Move with **A/D** or the **arrow keys**, and jump with **Space**. Add `-- --verify` to
replay a slope climb and one-way landing and exit after the window presents the result.

```text
cargo run --locked --example platformer_demo --features scene-cooked,physics-2d,presentation-2d,desktop-winit,render-wgpu
```

The [PBR demo](examples/pbr_demo.rs) draws a 3D scene and a 2D sprite into one target. Add
`-- --verify` for offscreen pixel, shadow, and steady-state allocation checks.

```text
cargo run --locked --example pbr_demo --features render-2d,render-3d,desktop-winit
```

Cook the small skinned fixture to exercise the archive and animation paths in the same demo.

```text
cargo run --locked -p nara_project --example cook_pbr_fixture -- pbr.npak
cargo run --locked --example pbr_demo --features render-2d,render-3d,desktop-winit,scene-cooked -- --verify-cooked pbr.npak
```

Use the same fixture importer to export a standalone game into a new directory.

```text
cargo run --locked -p nara_project --example cook_pbr_fixture -- --export pbr-dist
./pbr-dist/pbr-demo --verify-cooked pbr-dist/game.npak
```

On Windows the executable is `pbr-demo.exe`.

Enable `nara_project/baozi-importer` to discover and cook STL, OBJ, PLY, glTF, and GLB sources.
Register companions under the project's asset root with their own `.meta` sidecars. In development,
register the adapter with `nara_import_baozi::register` and mount the registry with
`RuntimeAssetSource::from_project_dir_with_importers`. Enable `nara_asset/hot-reload` and add
`nara_asset::watch::ProjectImportWatchPlugin` after `AssetPlugin` to refresh loaded products when
their sources or companions change. Exported games load the model, meshes, materials, images,
skins, and clips from `game.npak` with `scene-cooked`.

Re-run Cook or Export for projects with v1 `NMDL`, `NIMG`, `NMAT3`, or `NTLS` products. The
[integration notes](docs/architecture/baozi-and-fret-integration.md) cover Baozi import and
Fret hosting separately.

```text
cargo run --locked -p nara_project --features baozi-importer --example write_baozi_fixture -- baozi-demo
cargo run --locked -p nara_project --features baozi-importer --bin nara -- export baozi-demo --out baozi-dist --trusted
./baozi-dist/pbr-demo --verify-model a3f0ba10-0100-7000-8000-000000000002
```

Attach an `EnvironmentMap` to a 3D camera for linear HDR image-based lighting from a panorama
or six cubemap faces. A resident `Skybox` image supplies the same lighting path. Set
`Camera3d::msaa` to `MsaaSamples::X4` for four-sample coverage. Use `--verify-ibl`,
`--verify-local-shadows`, or `--verify-msaa` with `pbr_demo` to read back the effects.

Run the release stress scene to measure mixed rendering and check steady GPU allocations.

```text
cargo run --locked --release --example pbr_demo --features render-2d,render-3d,desktop-winit,gpu-timestamps -- --stress
```

Verify the external UI contract in a native window.

```text
cargo run --locked --example external_ui_smoke --features desktop-winit,presentation-ui,render-wgpu
```

On Linux, desktop audio builds require `libasound2-dev`, `libpipewire-0.3-dev`, `libclang-dev`,
and `pkg-config` on Debian and Ubuntu. The audio backend prefers an available PipeWire service
and can fall back to ALSA when the service is absent. Desktop audio binaries link to the
PipeWire and ALSA client libraries in either case. Optional gamepad support requires `libudev-dev`.

Create a standalone project from the engine checkout. The destination's parent must exist.

```text
cargo run --locked -p nara_project --bin nara -- new ../my-game --package my-game --nara-checkout .
cargo run --locked -p nara_project --bin nara -- check ../my-game
cargo run --locked -p nara_project --bin nara -- schema ../my-game --trusted
cargo run --locked -p nara_project --bin nara -- play ../my-game --trusted
cargo run --locked -p nara_project --bin nara -- export ../my-game --out ../my-game-dist --trusted
```

Use `--trusted` for projects whose Rust and Cargo build code you trust to run. Follow the generated
README for the project layout and [the first-game guide](docs/guides/first-2d-game.md) for edits
to the starter.

## Repository Layout

- `crates/`: engine modules and native adapters
- `src/`: the game facade
- `reference-game/`: the first complete headless and desktop game tracer
- `reference-game-3d/`: the standalone Relay Vault 3D game
- [`docs/architecture/`](docs/architecture/overview.md) contains the v2 architecture and accepted ADRs.
- [`docs/plans/`](docs/plans/v2-refactor-master-plan.md) contains the active roadmap and phase gates.

The `legacy/v0-imgui-reference` tag contains the previous editor, reference game, two-level game,
guides, and architecture records.

## License

Nara is available under either the Apache License 2.0 or the MIT License, at your option. See
`LICENSE-APACHE` and `LICENSE-MIT`.
