<p align="left">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/brand/nara-lockup-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/images/brand/nara-lockup-light.svg" />
    <img src="docs/images/brand/nara-lockup-dark.svg" alt="Nara — Open-Source Rust 2D/3D Game Engine" width="320" />
  </picture>
</p>

> **Write with Rust and AI. Polish visually. Ship lean 2D and 3D games to desktop and WebGPU.**

![Nara Painterly World — 50/50 Split Compare: PBR Left vs Multi-Pass Structure-Tensor Anisotropic Kuwahara Impasto Oil Right](docs/images/showcase/painterly-split-compare.webp)

*Zero-asset procedural Ghibli countryside world rendered in Nara (`examples/painterly_world/`): scene-linear AgX PBR on the left vs. a 3-subpass pure-WGSL Structure-Tensor Anisotropic Kuwahara `PostProcessPass` on the right, with wind-swaying procedural trees, GPU-instanced grass, volumetric clouds, and a `Spline3d` cyclist trampling foliage.*

Nara is an open-source 2D and 3D game engine written in Rust for developers, small teams, and
human-plus-AI workflows. Scenes, prefabs, sidecars, and typed schemas stay deterministic and
machine-readable so AI coding agents can inspect, edit, and verify games cleanly, while humans
edit scenes in a lightweight native editor with a live viewport, schema inspector, and supervised
Play. The standalone game runtime ships lean desktop executables and static WebGPU web bundles,
free of editor and authoring dependencies.

Rust is the first-party game-authoring language on `bevy_ecs` 0.20, with modular compile-time
plugin and runtime schema seams designed to grow cleanly without bloating core builds. Its runtime
is exercised by the Night Relay 2D reference game, the Relay Vault 3D reference game, and six
zero-asset 3D rendering and open-world showcases. APIs and project formats are still evolving ahead
of `v0.1.0`.

See the [strategy](STRATEGY.md), [architecture](docs/architecture/overview.md), and
[unified engine roadmap](docs/plans/v0.1.0-unified-engine-master-plan.md).

## 3D showcase

All renders below are real-time captures from Nara's built-in examples on **WGPU (`wgpu 31.0.1`)**
with zero external 3D models or texture files and **0 steady-state GPU buffer/texture allocations**:

| | |
| --- | --- |
| ![Archipelago Stress — Noon FFT Ocean](docs/images/showcase/archipelago-noon.webp)<br>**`archipelago_stress` (Noon FFT Ocean)** — 3-cascade JONSWAP IFFT infinite Ocean Clipmap, shallow caustics, `WaterFloater3d` sailboat carving Kelvin V-wakes, `262k`-blade wind-swept grass, 5 procedural PBR tree species, and moving cloud shadows. | ![Archipelago Stress — Sunset Godrays](docs/images/showcase/archipelago-sunset-godrays.webp)<br>**`archipelago_stress` (Sunset & Godrays)** — Volumetric CSM light shafts streaming past the coastal lighthouse, emerald wave-crest subsurface scattering, and curved planetary clouds. |
| ![Archipelago Stress — Starry Night](docs/images/showcase/archipelago-starry-night.webp)<br>**`archipelago_stress` (24h Starry Night)** — Sidereal starfield, procedural Milky Way with dark dust rifts, high-altitude cirrus, `AutoExposure3d` luminance histogram adaptation, and warm beacon/boat lanterns. | ![Painterly World — Night Cafe](docs/images/showcase/painterly-night-cafe.webp)<br>**`painterly_world` (Night Cafe Mode)** — Lantern-swirled Anisotropic Kuwahara oil brushstrokes, Prussian-blue twilight grading, starry sky shimmer, and glowing shoji pavilion lights (plus Ghibli Toon & Watercolor modes). |
| ![Render Foundry — 128-Light PBR & 3D UI](docs/images/showcase/render-foundry-pbr.webp)<br>**`render_foundry` (Production PBR & WESL)** — 128 Clustered Forward local lights, Clearcoat/Sheen/custom WESL materials, 4× MSAA + GTAO, live RTT monitor, and depth-tested `WorldUi3d` Fret panels. | ![Toon Shrine — Custom L4 Cel Pipeline](docs/images/showcase/toon-shrine-noon.webp)<br>**`toon_shrine` (Custom L4 Toon Pipeline)** — Multi-pass `RenderViewPass` anime cel shading, welded-normal inverted-hull outlines, shared depth/normal ink creases, comic halftone mode, and Fret HUD. |

Run any showcase interactively. Add `-- --verify --output-dir ./shots` for headless verification and PNG capture.

```text
cargo run --locked --example ghibli_seasons --no-default-features --features dev-3d
cargo run --locked --example archipelago_stress --no-default-features --features dev-3d,serde
cargo run --locked --example painterly_world --no-default-features --features dev-3d
cargo run --locked --example render_foundry --no-default-features --features dev-3d
cargo run --locked --example toon_shrine --no-default-features --features dev-3d
cargo run --locked --example character_physics_showcase --no-default-features --features dev-3d,baryx-afterpose,render-diagnostics
```

## 2D showcase

Night Relay puts sprites, tilemaps, camera follow and shake, layered lights, a Fret HUD, gamepad
rebinding, and two sectors into a playable top-down game. Open it in source mode to see scene,
prefab, and texture edits while you play. [Night Relay](reference-game/README.md)

```text
cargo run --manifest-path reference-game/Cargo.toml --locked --features desktop,hot-reload --bin game
```

The compact `first_game` example brings fixed-step movement, sprite animation, a tilemap, collision
audio, and a HUD into one Rust file. Use WASD to move. The platformer demo adds a slope and one-way
platforms for testing jump and landing. [First 2D game guide](docs/guides/first-2d-game.md)

```text
cargo run --locked --example first_game --no-default-features --features full-2d
cargo run --locked --example platformer_demo --no-default-features --features 2d,desktop-winit
```

## Why Nara

- **Deterministic source of truth**: Plain RON scenes and prefabs, UUID `.meta` sidecars, and
  `#[derive(Schema)]` catalogs keep diffs small, tooling predictable, and unknown components intact.
- **Built for fast verification**: Deterministic fixed-step simulation, input replay, and offscreen
  WGPU rendering support repeatable headless checks for both CI and AI-assisted iteration.
- **Lean shipping games**: Separate `headless`, `2d`, `3d`, `full-2d`, and `full-3d` profiles keep
  editor UI, model parsers, and the WESL authoring compiler out of exported desktop executables
  and static WebGPU bundles.
- **Visual authoring without lock-in**: A dedicated editor core (`nara_editor_core`), world-space
  gizmos, live asset hot reload, and supervised Play keep editing and runtime execution cleanly
  isolated.

## Current Product Slice

- `App` and `DefaultPlugins` provide Bevy ECS 0.20, messages, states, task pools, deterministic
  fixed stepping, replay, profiling, and a Winit runner for desktop and WebGPU browsers.
- Rapier 2D and 3D provide fixed-step pose interpolation, ECS character motors, detailed contacts
  and sensor events, CCD, joints, and mesh and convex colliders in 3D. `ActionTrigger` recognizes
  holds, taps, and chords. `ActionBuffer` retains presses per seat, and ECS `Window` settings
  synchronize with the native window during play. [Input in the 2D quickstart](docs/guides/first-2d-game.md#add-movement-and-an-action)
- Cooked 3D navigation supports agents with RVO avoidance, dynamic obstacles, and off-mesh links.
  Kira supplies 3D spatial attenuation, Vorbis and Opus streaming, playback control, and crossfade.
- Create a `Camera` with `Camera::flat_2d()` or `Camera::pbr_3d()`. Both pipelines use the same
  `CameraRigPlugin`. To change music by location, install `AtmosphereMusicPlugin` with audio and
  the rig, supply `AtmosphereMusic` and a `PrimaryMusicObserver`, and insert a `MusicDeck`.
  Only the selected player or listener drives next-bar transitions, even with several views.
- Both renderers use `CompiledRenderGraph` (with cross-frame persistent ping-pong textures and
  temporal reprojection) and support `RenderLayers`. The 2D renderer includes sprites, tilemaps,
  tiled 2D lighting with JFA SDF soft shadows, particles, and trails. The 3D renderer includes
  metallic-roughness PBR, clustered forward local lighting, dynamic 24h atmospheric sky + HDR IBL,
  compute histogram `AutoExposure3d`, cascaded and local atlas shadows, fused GTAO/SSIL, optional
  `nara_gi_3d` (`SscsSettings`, toroidal `DdgiVolume3d`, `GiDirtyRegion3d`, `GiEmissiveProxy3d`),
  4× MSAA, GPU-driven Hi-Z culling, skinning, `MeshBuilder3d` procedural geometry, custom
  `ShaderMaterial3d` hooks (including `vertex_displace`, `direct_light_custom`/`indirect_light_custom`,
  and `FullPbr` custom transmission), GPU compute mesh/atlas/billboard particles, `TaaSettings`,
  `SsrSettings`, `DepthOfFieldSettings` (`CameraLens`/`LensTrack`), `MotionBlurSettings`,
  `PainterlySettings3d`, `InkCreaseSettings3d`, multiscale bloom, dual-LUT `ColorGradingSettings`,
  ACES/AgX tone mapping, trails, textured decals, and level-of-detail groups. `nara_world_3d` adds
  continuous `EnvironmentFrame3d`/`EnvironmentHistory3d`, 16-layer clipmap terrain
  (`Terrain3dSource`/`TerrainMaterialSet3d`), `River3d`/`HydrologyField3d` with bank-first winter
  freeze and HDR `WaterPlanarReflectionRig3d`, `SurfaceAccumulation3d` (snow/wetness/litter/frost),
  GPU-instanced wind/trampling grass, seasonal procedural PBR trees with `.glb` export, 3-cascade
  JONSWAP IFFT infinite ocean + buoyancy, `HeroCloudVolume3d`/`CloudWeatherMap3d` planetary clouds
  with Cloud IBL and shadows, and CSM volumetric godrays.
- `nara_net` provides GPU/window/Fret/`web-sys`-free multiplayer networking over `reelback 0.2.0`
  (`net`, `net-ecs`, `net-rollback`, `net-simnet`, `net-relay`, `net-trace`, `net-udp`,
  `net-baryx-2d`, `net-baryx-3d`) unifying Mode A `ArenaHost` rollback, Mode B `AuthorityHost`
  state replication + prediction, Mode C `RelayHost`, 2D/3D Baryx/Rapier & navigation checkpoints,
  and headless `SyncTest`.
- UUID sidecars identify assets. Baozi imports glTF, GLB, OBJ, PLY, and STL, with atomic hot reload
  and BC4, BC5, and BC7 mip baking. Adapters without BC support use CPU decoding. The `nara` CLI
  provides `new`, `check`, `run`, `build`, `export`, `clean`, `codegen`, `inspect`, `find`,
  `explain`, `asset`, `ui`, `verify`, `replay`, `capture`, `session`, `mcp`, `completions`, and `help`.
- `nara_ui` mounts hostless Fret `.fretb` documents (`UiDocument::from_fretb`, `UiOverlay`,
  `UiLivePreviewMode::Live`) as screen HUDs, offscreen images, and interactive ECS `WorldUi3d`
  panels sharing the game's input routing and WGPU device. The native `fret-host` + `dockspace`
  editor provides a zero-copy WGPU scene view, dockable/floating panels, schema editing, and
  supervised Play directly from the main workspace.

## Platform Support Matrix

| Platform | Rendering | Device audio | Gamepad and rumble | Verification |
| --- | --- | --- | --- | --- |
| Windows | Direct3D 12, Vulkan | WASAPI | Windows Gaming Input through Gilrs | Native GPU, audio, and gamepad provider checks |
| Linux | Vulkan | ALSA or native PipeWire with ALSA fallback | evdev through Gilrs | WSL2 software Vulkan and virtual devices. Native hardware sign-off pending. |
| macOS | Metal | CoreAudio | GameController and CoreHaptics for supported controllers | Apple M4 passed native rendering and CoreAudio. Physical controller and rumble verification pending. |

The release verification record covers the exercised paths and hardware at that source cut.
[Release verification](docs/plans/v2-refactor-master-plan.md#v010-release-candidate)

## Requirements

- Rust 1.100.0 or newer
- `cargo-nextest` 0.9.138 for the documented test workflow
- A WGPU-capable adapter for desktop rendering. The Windows probes cover Direct3D 12 and Vulkan.
- Linux builds with `desktop-winit` require the libudev development headers (`libudev-dev` on Debian and Ubuntu).

## Feature profiles

Choose a tier with `--no-default-features --features <profile>`.

| Tier | Profiles | Use |
| --- | --- | --- |
| Development | `dev-2d`, `dev-3d` | Desktop iteration with Winit, audio, gamepads, cooked scenes, replay, hostless UI, `load_image`, WESL, live metrics (`F3`/`F12`), and GPU timestamps. `dev-2d` includes `nav-bake-2d`. `dev-3d` includes world rendering and `nav-bake-3d`. |
| Full runtime | `full-2d`, `full-3d` | Lean shipping builds (desktop and WebGPU) with cooked scenes, Winit, hostless UI, saves, replay, audio, gamepads, and navigation. Shipping builds exclude project asset importers, the WESL runtime compiler, and Fret source compilers. Fret retains PNG decoding for OpenType bitmap glyphs. `full-3d` also includes terrain, foliage, trees, ocean, clouds, and godrays. |
| Minimal rendering | `2d`, `3d` | Headless WGPU rendering, input, and Rapier for the selected dimension (no window or audio device; use `dev-*`/`full-*` or add `desktop-winit` to open a window). `3d` includes cooked scene loading. |
| Simulation | `headless` | App, ECS, assets, and spatial state for tests and servers. Add `physics-2d` for Rapier 2D or `replay` for fixed input recording and playback. |

Use `nara::prelude::*` for common game types and scene APIs.
The renderer modules are `nara::render2d` and `nara::render3d`. Use `nara::render_core` for shared
frame types and `nara::render_wgpu` for GPU hosting. The five runtime profiles build for
`wasm32-unknown-unknown`. The full profiles open a WebGPU canvas and enable Web Audio, browser
gamepads, and IndexedDB saves.

| Optional feature | Capabilities |
| --- | --- |
| `audio-device` | Device audio through CPAL on desktop and Web Audio in browsers |
| `audio-pipewire` | Device audio with native PipeWire and fallback to ALSA on Linux |
| `audio-occlusion-3d` | 3D physics-driven audio occlusion (`AudioOcclusion3dPlugin`) |
| `gi-3d` | WebGPU-Core `nara_gi_3d`: contact shadows (`SscsSettings`) and toroidal `DdgiVolume3d` |
| `world-3d` / `world-3d-sim` | Terrain, rivers/hydrology, ocean, surface accumulation, clouds, foliage, and procedural trees (full render vs headless sim) |
| `ragdoll` | 3D physics ragdoll bridge (`Ragdoll3dPlugin`) |
| `net` / `net-ecs` / `net-rollback` / `net-udp` / `net-baryx-*` | GPU/window/`web-sys`-free `reelback 0.2.0` replication (`SchemaTable`), Mode A/B/C rooms (`ArenaHost`/`AuthorityHost`/`RelayHost`), chunked `reelback-udp`, CoW Baryx rollback, and headless `SyncTest` |
| `save` / `web-save` | Portable `NSAV` v1 persistence (`SaveManager`, `SaveStore`, and browser IndexedDB backend) |
| `presentation-ui` | Built-in WGPU Fret `.fretb` HUD & manual world panels (add `scene-3d` / `nara_ui/world-ui` for ECS `WorldUi3d`) |
| `ui-source` / `ui-authoring` | Source `.fret` parsing, `compile_fretb`, and Cook authoring importers |
| `shader-wesl` / `shader-authoring` | Development WESL compilation and 2D/3D/post-process WESL source importers |
| `material-authoring` | Standalone 2D `.2d.wesl`/`.2d.wgsl` material authoring importer |
| `nav-2d` / `nav-3d` | Cooked 2D/3D navigation (`NavMesh*Asset`, `NavMesh*Query`, `NavAgent*`) |
| `nav-bake-2d` / `nav-bake-3d` | Spade 2D baking and Recast 3D / tiled navigation baking |
| `debug-draw` / `debug-hud` / `gpu-timestamps` | Immediate-mode debug geometry, `F3`/`F12` metrics HUD (`DebugHudConfig`), and GPU timing scopes |
| `parallel-executor` / `profiling` | Multi-threaded ECS schedule execution and tracing/span profiling hooks |

For native gamepads in a standalone Linux game, use
`DefaultPlugins::new("My Game").with_process_owned_gamepad(true)`. The evdev worker shuts down
when the process exits. Pass `false` for input without rumble. The same builder works on Windows
and macOS and selects the browser gamepad provider on Wasm.

Cook accepts sprite hooks in `.2d.wgsl` or `.2d.wesl`, 3D material hooks in `.3d.wgsl` or `.3d.wesl`,
and complete post-process shaders in `.post.wgsl` or `.post.wesl`. Bare `.wesl` and `.wgsl` files are
discovered as `nara.shader-lib` shared library modules imported through `package::` (alongside embedded
`nara::` helpers such as `nara::post`) and are compiled through entry shaders rather than delivered
standalone. Plain `.2d.wgsl`, `.3d.wgsl`, and `.post.wgsl` entries accept `settings: ()`, while
`.wesl` entries also accept conditional flags with `settings: (features: {"FEATURE": true})`.
Development source mounts with `shader-authoring` (or `material-authoring` + `shader-wesl`) can
register `render2d::material::register_wesl_importers` and watch entry and module edits.
`shader-authoring` also exposes `render_core::shader::register_post_process_wesl_importer` for
`.post.wesl` / `.post.wgsl` shaders. The archive stores WGSL. See the
[shaders and rendering guide](docs/guides/shaders-and-rendering.md) and
[shader architecture](docs/architecture/adr/ADR-003-shared-gpu-rendering-and-color.md#shader-modules).

Add `.nav2d.ron` or `.nav3d.ron` recipes to the delivery assets for the selected dimension. Cook
stores HODXBN v1 products with distinct `NavMesh2d` and `NavMesh3d` archive kinds. In 2D, load
`NavMesh2dAsset` and query it with `NavMesh2dQuery`. In 3D, load `NavMesh3dAsset`, build a
`NavMesh3dQuery`, and pass the resulting paths to `NavAgent3d`. The Relay Vault recipe defines agent
clearance and static geometry. [Relay Vault recipe](reference-game-3d/assets/vault.nav3d.ron)

## Quick Start

Install the project CLI from the engine checkout and generate a standalone game in a new directory.

```text
cargo install --locked --path crates/nara_cli --bin nara
nara new ../my-game --engine-path .
cd ../my-game
nara check
nara run --source --trusted
```

The directory name supplies the Cargo package name. Use `--template 3d` to start with a 3D scene.
`cargo run` also opens the starter window. Project commands use the current directory when you omit
it. Run `nara help check` for check options. [2D quickstart](docs/guides/first-2d-game.md) ·
[3D quickstart](docs/guides/first-3d-game.md)

`nara inspect project` inventories the project, assets, and schema cache without running project code.
Use `nara inspect scene <scene>` or `nara inspect asset <asset>` with a UUID or a project-relative
or asset-root-relative path. Use `nara asset schema-refresh --trusted` to rebuild the schema cache.

Choose a project with `-p <dir>` or `NARA_PROJECT_ROOT`. The default is the current directory.
Use `nara help --json` for the command tree, `nara help capture scene --json` for one command,
and `nara completions powershell` for shell completion. See the [CLI workflow](docs/guides/editor-and-workflow.md).

Use `--json` for one versioned report on stdout or `--format json-lines` for individual
diagnostics followed by a summary. Progress and build logs go to stderr. MCP reserves stdout for
JSON-RPC. `nara inspect schema` prints the raw catalog by default. `--json` wraps it under `catalog`.

| Exit code | Result | JSON `failure_kind` on error |
| --- | --- | --- |
| `0` | Success | |
| `1` | Project, check, budget, or replay failure | `domain` |
| `2` | Invalid CLI arguments or usage | `usage` |
| `3` | Trust, sandbox, resource, or tool failure | `tool` |

Install the optional GPU helper with `cargo install --locked --path tools/nara_shot --bin nara-shot`.
Use `nara capture scene -p <project> --out shot.png --json` to capture the first delivery scene from
`.nara/derived/cook/game.npak`. Select another scene by path or UUID with `--scene`. Use `--archive` for a
specific archive or `--cook` to bake one. `--cook --trusted` permits the project schema exporter to run.
Set `NARA_SHOT_BIN` or pass `--helper` if the matching helper is installed separately. Capture
reports include the resolved camera, time step, GPU adapter and file hashes. Use `--compare` with
`--max-mean-abs-error`, `--max-outlier-ratio`, or `--max-channel-diff` to enforce image budgets.
PNG output uses sRGB with straight alpha by default (`srgb-straight`). Use `srgb-opaque` to
composite over black and save opaque sRGB. The capture timeout defaults to 120 seconds and can
be changed with `--timeout 90s`.
Captures render cooked components. Geometry and effects created by game code require a game-owned probe.
From the cooked Night Relay project, run
`nara capture budget --scene night-relay.scene.ron --json --frames 60` and redirect stdout to `budget.json` to
sample offscreen runtime metrics. The report identifies the scene UUID, archive BLAKE3 hash, GPU
adapter, and skipped component and dependency counts. Use
`nara verify budget --budget-report budget.json --max-entities 250` to verify the report.
Use `nara verify budget --scene night-relay.scene.ron --trusted` to capture and verify in one
command. Add `--strict` to require zero skipped components and dependencies. Night Relay has
game-owned components, so strict mode requires a game-owned probe that loads them and reports
the skip counts.
Put repeatable limits in `[verify.budget]` in `nara.toml`.

Use `nara replay compare <expected.json> <actual.json> --json` to locate the first differing tick.
Metadata differences appear as warnings even when simulation digests agree. Games can implement
`nara replay run -p <project> --trusted --log <expected.json> --json` by reading the log from
`NARA_REPLAY_LOG` and serializing `FixedInputReplay::verification_report` to `NARA_REPLAY_REPORT_OUT`.
The game supplies its own digest and provenance and stops after the final tick or first failure.

To export a web bundle, install the Rust browser target and the `wasm-bindgen-cli` version that
matches the game's lockfile. Both reference games use `0.2.132`.

```text
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version 0.2.132
cargo run --locked -p nara_cli --bin nara -- export -p reference-game --target web --out ./night-relay-web --trusted
python -m http.server --directory ./night-relay-web
```

Open `http://localhost:8000` in a WebGPU browser. A click or key press enables audio. Serve the entire
output directory, including the bootstrap, stylesheet, and any `snippets/` generated by wasm-bindgen.
Use HTTPS for remote hosting. `[delivery].scenes`, `assets`, and `boot_assets` accept asset paths or
UUIDs. Both starters use `[delivery].scenes[0]` as the entry scene. Cook records its product key in
the desktop archive and the Web boot pack. Other web scenes fetch their packs on demand. Set
`delivery.web_features` to override the extra Cargo features used for web export.

Cook and Export read source assets and sidecars. Use `nara check --fix` to register
missing sidecars and report their UUIDs. Commit the game's `Cargo.lock` before export. Export uses
Cargo `--locked` for dependency resolution and builds. Use `--unlocked` to let Cargo create or
update the lockfile. The JSON report includes the Rust toolchain, lockfile BLAKE3 hash, active game
features, and `wasm-opt` version when used. Web export checks for `nara_segmented_start` before
publishing the bundle.

Cook and run [Relay Vault](reference-game-3d/README.md), the 3D reference game.

```text
nara build -p reference-game-3d --trusted
cargo run --locked --manifest-path reference-game-3d/Cargo.toml -- --project reference-game-3d
```

Run the [game UI example](examples/game_ui/main.rs) for a Fret menu with gamepad navigation,
CJK input, and an ECS data binding. Press F3 for renderer metrics and F12 to inspect the UI
under the pointer.

```text
cargo run --locked --example game_ui --features desktop-winit,debug-hud,audio-device,gamepad
```

Follow the [native editor guide](docs/guides/native-editor.md) to edit Night Relay and play the
current edit directly from the workspace (`cargo run --locked -p nara_editor -- --project reference-game`).

### Cook features

`nara_cook` enables `2d`, `3d`, and `baozi-importer` by default. Source-only desktop tooling can
select the features that match the project.

| `nara_cook` feature | Capabilities |
| --- | --- |
| `2d` | 2D delivery, sprite shaders, and `.nav2d.ron` baking |
| `3d` | 3D delivery, PBR shaders, pipeline manifests, and `.nav3d.ron` baking |
| `baozi-importer` | 3D delivery with glTF, GLB, OBJ, PLY, and STL import |
| `source-preview` | Mounts authored assets in desktop development builds and enables hot reload support |
| `schema-2d`, `schema-3d` | Adds physics schemas for the selected dimension |
| `delivery` | Shared Cook and Export infrastructure included by `2d`, `3d`, and `source-preview` |

### Linux dependencies

Install `libasound2-dev` and `pkg-config` on Debian or Ubuntu for `audio-device`, which the full
profiles enable. ALSA can use the system's `pipewire-alsa` plugin. To link native PipeWire with
ALSA fallback, enable `audio-pipewire` and install `libpipewire-0.3-dev` and `libclang-dev`.
Optional evdev gamepad support requires `libudev-dev`.

## Examples, 3D PBR & Verification

The [platformer demo](examples/platformer_demo.rs) uses merged tile colliders, a slope, and one-way
platforms. Move with **A/D** or the **arrow keys**, and jump with **Space**. Add `-- --verify` to
replay a slope climb and one-way landing and exit after the window presents the result.

```text
cargo run --locked --example platformer_demo --no-default-features --features 2d,desktop-winit
```

The [PBR demo](examples/pbr_demo.rs) compares six spheres under the same HDR studio lighting.
The top row is dielectric and the bottom row is metallic. Roughness increases from left to
right (0.06, 0.32, 0.85). The spheres share a base color and use material factors directly.

```text
cargo run --locked --example pbr_demo --no-default-features --features 3d,desktop-winit,shader-reflect
```

Add `-- --verify-materials` to read back the material comparison. Use `-- --verify` with
`render-2d` enabled to check a separate scene with a 2D sprite, a 3D shadow, and skinning in
one render target.

Cook the small skinned fixture to exercise the archive and animation paths in the same demo.

```text
cargo run --locked -p nara_cook --example cook_pbr_fixture -- pbr.npak
cargo run --locked --example pbr_demo --features render-2d,render-3d,desktop-winit,scene-cooked,shader-reflect,gpu-resource-stats -- --verify-cooked pbr.npak
```

Use the same fixture importer to export a standalone game into a new directory.

```text
cargo run --locked -p nara_cook --example cook_pbr_fixture -- --export pbr-dist
./pbr-dist/pbr-demo --verify-cooked pbr-dist/game.npak
```

On Windows the executable is `pbr-demo.exe`.

The CLI enables `baozi-importer` by default so `nara_cook` can discover and cook STL, OBJ, PLY,
glTF, and GLB sources.
Register companions under the project's asset root with their own `.meta` sidecars. In development,
register the adapter with `nara_import_baozi::register` and mount the registry with
`RuntimeAssetSource::from_project_dir_with_importers`. Enable `nara_asset/hot-reload` and add
`nara_asset::watch::ProjectImportWatchPlugin` after `AssetPlugin` to refresh loaded products when
their sources or companions change. Exported games load the model, meshes, materials, images,
skins, and clips from `game.npak` with `scene-cooked`.

Cook writes NPAK v1 archives with v1 product formats, including `NMDL`, `NMSH`, `NMAT`, `NIMG`,
`NTLS`, the cooked UI document (`NUID`), and the cooked UI atlas (`NUIA`). Cook publishes a
segmented build at `.nara/derived/cook/assets.manifest` (`NMAN` v1), and Web Export publishes `assets.manifest`.
The L1 `NIC1` cache in `.nara/derived/import-cache/` (backed by optional OS-level L2 Shared DDC) stores import bundles and their input manifests. The
[integration notes](docs/architecture/baozi-and-fret-integration.md) cover Baozi import and Fret
hosting.

```text
cargo run --locked -p nara_cook --features baozi-importer --example write_baozi_fixture -- baozi-demo
cargo run --locked -p nara_cli --features baozi-importer --bin nara -- export -p baozi-demo --out baozi-dist --trusted
./baozi-dist/pbr-demo --verify-model a3f0ba10-0100-7000-8000-000000000002
```

To view real PBR assets, copy two CC0 models from a local
[Khronos glTF Sample Assets](https://github.com/KhronosGroup/glTF-Sample-Assets) checkout.
Use the files at `Models/<name>/glTF-Binary/<name>.glb` and place them in
`target/pbr-khronos-samples/assets/`.

| Model | Source UUID | What to look for |
| --- | --- | --- |
| `MetalRoughSpheresNoTextures` | `90c89863-4739-4c7b-b84d-36028a063298` | Gray and gold spheres that vary the material factors. |
| `WaterBottle` | `c5190e73-3cda-41d2-9ea7-5e40c3b3d220` | Base color, metallic-roughness, normal, occlusion, and emissive texture slots. |

Next to each GLB, create `<name>.glb.meta` with its source UUID.

```text
AssetMeta(id: "<source-uuid>", importer: "nara.baozi", settings: ())
```

Save the following as `target/pbr-khronos-samples/nara.toml`.

```toml
[project]
name = 'Khronos PBR samples'
version = '0.1.0'

[delivery]
assets = ['90c89863-4739-4c7b-b84d-36028a063298', 'c5190e73-3cda-41d2-9ea7-5e40c3b3d220']
```

Cook the archive with Baozi and open the water bottle. Press **←/→** to orbit the model. Use the
other UUID to view the sphere array. `--verify-model` checks either model offscreen.

```text
cargo run --locked --release -p nara_cli --features baozi-importer --bin nara -- build -p target/pbr-khronos-samples
cargo run --locked --example pbr_demo --features render-3d,desktop-winit,scene-cooked,shader-reflect -- --model c5190e73-3cda-41d2-9ea7-5e40c3b3d220 target/pbr-khronos-samples/.nara/derived/cook/game.npak
```

Attach an `EnvironmentMap` to a 3D camera for linear HDR image-based lighting from a panorama
or six cubemap faces. A resident `Skybox` image supplies the same lighting path. Set
`Pbr3dCameraConfig::msaa` to `MsaaSamples::X4` for four-sample coverage. Use `--verify-ibl`,
`--verify-local-shadows`, or `--verify-msaa` with `pbr_demo` to read back the effects.

Run the release stress scene to measure mixed rendering and check steady GPU allocations.

```text
cargo run --locked --release --example pbr_demo --features render-2d,render-3d,desktop-winit,gpu-timestamps,shader-reflect -- --stress
```

Verify the external UI contract in a native window.

```text
cargo run --locked --example external_ui_smoke --features desktop-winit,presentation-2d,presentation-ui
```

### Build and test

```text
cargo check --workspace --locked
cargo nextest run --locked
cargo nextest run --locked -p nara --test integration --features desktop-winit,debug-hud,render-3d,presentation-2d --run-ignored only -E 'test(/^ordered_hierarchy::/)'
cargo run --locked --example game_ui --features desktop-winit,debug-hud,audio -- --verify-window
```

## Repository Layout

- `crates/` contains engine modules and native adapters.
- `src/` contains the game facade.
- `reference-game/` and `reference-game-3d/` contain Night Relay and Relay Vault.
- `examples/game_ui/` demonstrates Fret game UI. `crates/nara_editor/` hosts the native `fret-host` + `dockspace` editor.
- [`docs/guides/`](docs/guides/) contains game and editor guides.
- [`docs/architecture/`](docs/architecture/overview.md) contains the architecture overview and accepted ADRs.
- The [unified engine roadmap](docs/plans/v0.1.0-unified-engine-master-plan.md) contains the active milestone gates.
- [`CHANGELOG.md`](CHANGELOG.md) describes release changes and migration steps.

The `legacy/v0-imgui-reference` tag contains the previous editor, reference game, two-level game,
guides, and architecture records.

## License

Nara is available under either the Apache License 2.0 or the MIT License, at your option. See
`LICENSE-APACHE` and `LICENSE-MIT`.
