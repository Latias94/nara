# ADR-001: Workspace Boundaries, Four-Repo Pillars, and Shipping Purity

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Night Relay, Relay Vault and editor workflows require lean desktop and WebGPU runtime graphs,
separate authoring dependencies and a single WGPU identity per host for shared textures.

## Decision Outcome

### Ecosystem and ownership

| Repository | Contract |
| --- | --- |
| `nara` | Own the engine, reference games, and workflows. Use Rust Edition 2024 and MSRV `1.100.0`. |
| `baozi` | Import GLB, glTF, VRM, OBJ, PLY, and STL through the authoring-only `nara_import_baozi`. Use crates.io `baozi = "0.4.0"`, currently locked to `0.4.0`. |
| `dockspace` | Use the crates.io `0.11` release (currently `0.11.1`) as the docking session engine integrated directly by `fret-host` in `nara_editor`. |
| `fret` | Pin every `fret-*` package, including hostless `fret-base` and native `fret-host`, to `b1dae56a2f3bf29d32cec32c92f093e860487ab5` from `https://github.com/fret-ui/fret` across the active lockfiles. |

Dependencies point inward toward a dimension-independent, GPU- and window-free core. Runtime
crates own game services. `nara_scene_data` owns scene authoring documents, built-in component schemas, and spatial propagation.
`nara_content` owns localization and typed tables, `nara_save` owns NSAV v1 checkpoints, and opt-in
`nara_narrative` owns pure-data dialogue/quest graphs; all three stay independent of `nara_scene`.
`nara_render_data` owns GPU- and window-free shared/2D rendering components, cameras, and base
atmosphere; `nara_render_data_3d` splits out 3D-only authoring components and schemas. Both use
window-free `nara_render_frame` (`camera-bridge`/`camera-data`) and depend inward on scene services. The native shell connects the UI-framework-independent
`nara_editor_core` to those services. `nara_animation` owns skeletal poses, retargeting, and skin
bindings and depends inward on scene services. `nara_camera_rig` and `nara_picking` own paired 2D
and 3D features. They use CPU camera and presentation contracts. `nara_physics3d/ragdoll` owns
physical skeletons, and `nara_audio/occlusion-3d` samples the committed collision world.
`nara_render_3d` owns 3D extraction, GPU-driven culling, IBL, and pass recording directly; its
production graph excludes input, Rapier, camera rigs, and picking.

`nara_core::source` owns `AssetId`, source paths, and product references. `nara_reflect` uses
those values directly and owns native Schema field access independently of `nara_asset`.
`nara_asset_core` owns handles, catalogues, stores and `classification.rs`. `nara_asset_npak` owns
archive reads, segment verification and optional writes. `nara_asset_formats` owns payload codecs
and portable sidecar parsing. `nara_asset` orchestrates loading. Keep `nara_asset_authoring` outside
shipping and Wasm. Standalone watching uses image import and notifications. All five exclude WGPU and Winit.
`nara_scene` owns scene loading and `nara_scene_data` owns shared prefab target bindings.
`nara_animation` uses those seams for clips, graphs, tweens, and timelines. Only its `cook`
feature selects Spade for blend-space baking.

The root facade (`DefaultPlugins`, `prelude`) is the sole default member. `nara_editor` uses
`fret-host`, `dockspace` and `fret-ui-assets` without sibling checkouts. `nara_manifest` owns project
configuration. `nara_cook` owns Schema discovery, Cook, preview and Export. `nara_bake_lighting`
owns CPU lighting bake. `nara_project` coordinates workflows. `nara_cli` builds `nara` and dispatches
capture to the version-matched `nara-shot` executable. See [the workspace map](../overview.md).

### Runtime profiles and package identity

| Profile | Linked behavior |
| --- | --- |
| `headless` | Core simulation with zero input, GPU, windowing, Fret, or native device dependencies. Add `physics-2d` for Rapier 2D and `replay` for fixed input recording and playback. |
| `2d` | 2D rendering and Rapier 2D with no desktop shell, UI, audio devices, or 3D renderer and physics. |
| `3d` | 3D rendering, Rapier 3D, input, cooked content, and `ScenePlugin` for cooked scene loading. The profile stays free of Winit, UI, audio, navigation, and 2D rendering and physics. |
| `full-2d` | 2D plus Winit, hostless UI, replay, audio, gamepads, cooked content, scene loading, cooked 2D navigation, and `save`. |
| `full-3d` | 3D plus the same presentation, delivery, and save services, `world-3d` (`nara_world_3d`), and cooked 3D navigation. |

Keep every `nara_editor*` crate, project tooling, `dockspace`, `fret-host`, `fret-ui-assets`, `bevy_reflect`, model
parsers, authoring codecs (`image`/`zune-jpeg`/`image-webp`/`exr`), watchers, `nara_dev_protocol`, and `tempfile` outside all shipping profiles.
Reference-game lockfiles exclude editor crates. Open-GPUI, `gpui`, and `dear-imgui` are retired.
Fret's runtime PNG decoder is limited to bitmap font rasterization through `fret-render`.
`full-2d`, `full-3d`, `nara_ui/runtime`, and both reference-game shipping `desktop` profiles
mount `.fretb` and cooked UI with zero `fret-compiler` or `fret-syntax` dependencies.
Source authoring uses `ui-source` (included in `dev-2d` and `dev-3d`) or `ui-authoring` for Cook.
Headless project tooling, including `nara_nav_bake`, stays free of WGPU and Winit. `nara_manifest`
also excludes Rapier, Recast, and `nara_audio`. `nara_cook/2d` excludes `nara_render_data_3d`, Rapier 3D, Recast,
`nara_bake_lighting`, and `nara_pbr_shader`.
`nara_dev_protocol` owns supervised Play transport, Editor Control IPC, and visual verification DTOs.
`physics-2d` extends `runtime-core` and works independently of `runtime-2d` and `render-2d`.
`3d`, `full-2d`, and `full-3d` include cooked asset and scene loading by default; `headless` and
`2d` stay leaner and opt into `asset-cooked` or `scene-cooked` when needed. `nav-2d` and `nav-3d`
let `2d` and `3d` games opt into cooked `nara_nav`. `nara_nav_bake` provides Spade CDT, Recast,
and optional Rapier 3D scene baking. Runtime navigation dispatches rebakes through `NavTileBaker`.
`nara_save` is independent of scene loading. Both full profiles enable `save` on every target.
On `wasm32-unknown-unknown`, the facade's `web-save` selects `IndexedDbSaveBackend` and links
`web-sys`. Native full profiles stay free of `web-sys`. Browser profiles avoid `zstd-sys`.

Compile stock WESL in each owning renderer with GPU-free `nara_shader_build` and ship validated
WGSL. `nara_render_shaders` (zero-dep) publishes shared core/post WESL roots via Cargo `links`
(direct normal dep); `nara_render_frame` owns CPU frame/view/presentation/debug-draw contracts;
`nara_render_core` owns the shared WGPU runtime; `nara_render_host` owns presentation, surfaces,
`OffscreenRunner`, and PNG encoding; `nara_post_process` owns shared stock 2D/3D post-process and
custom fullscreen passes. `nara_pbr_shader` owns the PBR contract and `nara_post_process_3d` owns
3D-only passes. Cook and dev source mounts enable `shader-wesl` for runtime compilation.
Resolve one crates.io `wgpu = "=30.0.2"` identity per active lockfile across Nara, `nara_editor`,
and Fret. Check the all-feature workspace consumers with
`cargo tree --locked --workspace --all-features --invert wgpu --depth 1`. Keep engine and reference
package versions aligned in standalone manifests and local lockfile entries.

### Change and release gates

Use ordinary APIs or consolidate ownership when crates need shared internals. Use typed errors,
ordinary diagnostics, owned resource budgets, and RAII cleanup. These mechanisms replace private
driver tunnels, first-party anti-tamper hooks, manual byte-accounting ledgers, fixed-slot fault
routing, thread-local quarantine, library process aborts, and leaked GPU owners.

Remove superseded pre-1.0 APIs, frontends, features, and fixtures when their replacements land.
Preserve the old baselines at `legacy/v0-imgui-reference` and `legacy/v0-pre-slim` in Git.
Maintain one active roadmap. Target cold CI under 15 minutes and warm CI under 3 minutes.

[The boundary check](../../../ci/check_boundaries.py) applies these gates.

- **Enforced** checks keep Dockspace and other authoring dependencies out of shipping graphs on
  host and `wasm32-unknown-unknown`, including both reference games' `desktop` configurations.
  Each shipping profile resolves the same packages and features with Cargo's default selection
  and explicit `-p nara`. Cargo metadata verifies repository tool target references.
  These graphs also exclude development Play features and, where rendering is enabled, runtime
  WESL (`edges="normal"`). Native full profiles and native reference-game `desktop` graphs exclude
  `web-sys`. The script enforces one registry WGPU identity per lockfile, the shared Fret Git pin
  and its presence in this ADR, and aligned package versions. `nara_ui` with only `fret-authoring` stays free of `wgpu` and
  `winit` across all targets. `nara_animation`, `nara_render_data`, `nara_render_data_3d`, `nara_project`, and
  `nara_import_baozi` stay GPU- and window-free. `nara_animation/runtime` excludes Spade and RON,
  and all features of `nara_scene` exclude Spade. Rapier 2D uses `alloc` to keep Spade out of shipping profiles.
  Across all targets, `nara_reflect` excludes all asset crates, `nara_scene` excludes `nara_save` and
  `nara_content`, and all five shipping profiles exclude `tempfile` and `nara_dev_protocol`.
  `headless,physics-2d` excludes cooked archives, Zstd, `nara_input`, `nara_window`, `nara_render_2d`, `wgpu`, and `winit`.
  `headless,physics-3d` and `headless,ragdoll,world-3d-sim` preserve the same isolation.
  Both `nara_camera_rig` and `nara_picking` exclude WGPU, Winit, and `nara_pbr_shader` across all features and targets. `nara_render_shaders`, `nara_render_frame`, `nara_render_data`, and `nara_render_data_3d` stay
  GPU- and window-free; `2d`/`full-2d`, `nara_ui/runtime`, `nara_cook/{2d,schema-2d}`, `nara_camera_rig/{2d,schema-2d}`, `nara_render_data`, `nara_render_2d`, `nara_render_core`, `nara_animation`, `nara_geometry_gen`, and `nara_texture_gen` exclude `nara_render_data_3d`. `nara_render_core` excludes `winit`, `nara_render_host`, and
  `nara_post_process`, and `nara_animation` excludes `nara_render_data`. `nara_editor_core` unites
  headless documents, animation timelines, viewport math, Play, and IPC while excluding WGPU,
  Winit, UI frameworks, `nara_project`, and non-proc-macro `syn` across all targets. The WGPU viewport and gizmo exclude UI frameworks. The script rejects retired Rust patterns,
  raw `.wgsl` files under `crates/`, cross-crate `cargo package` `include_*!`/`#[path]` escapes,
  machine-local paths in release docs, missing MIT or Apache licenses, starter WGPU patches, and
  Linux audio graphs that lose ALSA or the full profiles' PipeWire support. Enforced limits are
  2,000 Rust lines in root `src/`, 100 in `examples/first_game.rs`, and non-proc-macro DAG depth
  (required <= 7, full <= 17).
- **Measured** thresholds warn above 150 lines per ADR, 1,500 lines in root `src/`, 45,000
  production Rust lines per crate, and DAG depth > 7 required / > 16 full.

## Consequences & Trade-offs

- Games and tools can qualify their own feature graphs while sharing typed GPU resources where needed.
- Upstream GPU or UI upgrades require coordinated lockfile checks. Build-time compilation and
  host tooling carry dependencies that the shipped game can leave out.

## Considered Options

- **Inward dependencies and one registry WGPU**. Accepted because shared GPU handles stay type-compatible
  and each product can link only the services it uses.
- **Mixed WGPU versions or forks**. Rejected because version and source both affect type identity.
- **Authoring or editor in runtime profiles**. Rejected because cooked loading and hostless UI cover
  the shipping needs with a smaller graph.
- **Standalone capture package**. Accepted so GPU capture depends on the facade through its public
  runtime features and the facade's package graph stays independent of the capture helper.
