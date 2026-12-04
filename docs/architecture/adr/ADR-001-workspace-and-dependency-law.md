# ADR-001: Workspace Boundaries, Four-Repo Pillars, and Shipping Purity

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Night Relay, Relay Vault, and real editor workflows drive engine changes. Standalone desktop and
WebGPU games need lean runtime graphs. Authoring, model import, and native editing need distinct
dependencies. Shared textures require Cargo to resolve the same WGPU package identity in each host.

## Decision Outcome

### Ecosystem and ownership

| Repository | Contract |
| --- | --- |
| `nara` | Own the engine, reference games, and workflows. Use Rust Edition 2024 and MSRV `1.97.1`. |
| `baozi` | Import GLB, glTF, OBJ, PLY, and STL through the authoring-only `nara_import_baozi`. Use crates.io `baozi = "0.1"`, currently locked to `0.1.1`. |
| `dockspace` | Use the crates.io `0.1.0` release as the docking session engine. `fret-host` integrates it directly for M15B. |
| `fret` | Pin `fret-core`, `fret-data`, `fret-render`, `fret-wgpu`, and `fret-widgets` together at `5a5e2fbf` until Plan 13 and direct host docking are qualified. |

Dependencies point inward toward a dimension-independent, GPU- and window-free core. Runtime
crates own game services. The native shell connects the UI-framework-independent `nara_editor_core`
to those services. Keep `nara_project` and `nara_import_baozi` free of `wgpu` and `winit`.

The root facade exposes `DefaultPlugins` and `prelude` alongside 24 member crates under `crates/`.
The standalone editor workspace holds the two frozen crates `nara_editor` and `nara_editor_viewport`.
The root package builds `tools/nara_shot/main.rs` as a separate `nara-shot` executable only with
`tool-shot`. The headless CLI dispatches it out of process. See [the workspace map](../overview.md).

### Runtime profiles and package identity

| Profile | Linked behavior |
| --- | --- |
| `headless` | Core simulation and replay with zero GPU, windowing, Fret, or native device dependencies. |
| `2d` | 2D rendering and Rapier 2D with no desktop shell, UI, audio devices, or 3D renderer and physics. |
| `3d` | 3D rendering, Rapier 3D, and input with no desktop shell, UI, audio devices, or 2D renderer and physics. |
| `full-2d` | 2D plus Winit, hostless UI, replay, audio, gamepads, and cooked loading. |
| `full-3d` | 3D plus the same presentation and delivery services and cooked 3D navigation. |

Keep editor, `nara_project`, Open-GPUI, `dockspace`, `fret-host`, `bevy_reflect`, model parsers,
authoring codecs and watchers, and the development channel outside all five shipping profiles.
`3d`, `full-2d`, and `full-3d` include cooked asset and scene loading by default; `headless` and
`2d` stay leaner and opt into `asset-cooked` or `scene-cooked` when needed. `nav-3d` lets `3d`
games opt into cooked `nara_nav`. Cook and explicit `nav-bake` users can also link the Recast
baker. Browser profiles avoid `zstd-sys`.

Build stock shaders with WESL in `nara_render_core` and ship validated WGSL. Cook and development
source mounts enable `shader-wesl`. Code-first games can opt in explicitly to runtime compilation.
Resolve one crates.io `wgpu = "=30.0.2"` identity per active lockfile across Nara, the frozen
Open-GPUI integration, and Fret. Check the all-feature workspace consumers with
`cargo tree --locked --workspace --all-features --invert wgpu --depth 1`. Keep engine and reference
package versions aligned in standalone manifests and local lockfile entries.

### Change and release gates

Use ordinary APIs or consolidate ownership when crates need shared internals. Use typed errors,
ordinary diagnostics, owned resource budgets, and RAII cleanup. These mechanisms replace private
driver tunnels, first-party anti-tamper hooks, manual byte-accounting ledgers, fixed-slot fault
routing, thread-local quarantine, library process aborts, and leaked GPU owners.

Remove superseded pre-1.0 APIs, frontends, features, and fixtures when their replacements land.
Preserve the old baselines at `legacy/v0-imgui-reference` and `legacy/v0-pre-slim` in Git.
Keep root `src/` within 1,500 Rust lines and `examples/first_game.rs` within 100. Review crates over
30,000 Rust lines. Maintain one active roadmap, at most 25 active documents, and at most 150 lines
per ADR. Target cold CI under 15 minutes and warm CI under 3 minutes.

[The boundary check](../../../ci/check_boundaries.py) inspects profile dependencies, the resolved
lockfile versions, source patterns, size budgets, and portable paths in active release documents.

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
- **A new workspace crate for each CLI helper**. Rejected because an opt-in binary target already
  isolates capture and avoids another package and version boundary.
