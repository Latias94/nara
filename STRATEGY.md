# Nara strategy

Nara is an open-source 2D and 3D game engine in Rust built for **human-and-AI co-creation, visual
polish, and lean desktop and WebGPU delivery**. Rust is the first-party programming language.
Deterministic text scenes, stable asset identities, typed schemas, and headless verification let
AI coding agents and automated tooling work safely alongside artists and designers polishing the
same project in a lightweight native editor.

## Product direction

- **One source of truth for humans and agents.** Keep scenes, prefabs, sidecars, and component
  schemas plain, deterministic, and versioned so visual editor changes, Rust code, CLI inspection,
  offscreen visual captures, and fixed-step replays operate on the exact same contracts.
- **Grow the engine from complete games.** Use `reference-game` (Night Relay) to prove the public
  2D runtime, headless simulation, and desktop/WebGPU presentation. Use `reference-game-3d`
  (Relay Vault) to prove skinned models, fixed-step 3D physics and navigation, PBR presentation,
  spatial audio, snapshot Play, and standalone export. Use **Tideport — The Last Train** to
  exercise a 12-minute evacuation with 512 residents, a shared rail and ferry crossing,
  changing weather, adaptive music and save continuity.
- **Deliver a lean visual workflow.** Build a standalone Fret and Dockspace editor with live 2D
  and 3D viewports, schema-driven authoring, look-dev overrides, and supervised Play with live
  runtime inspection for external Rust projects.
- **Keep shipping games small and independent, with tiered platform ceilings.** Exclude editor
  tooling, authoring parsers, and development protocols from shipping binaries. Share one unified
  core (ECS, deterministic physics, animation, assets, narrative, saves, Fret UI, and a Tier 0
  WebGPU Core rendering baseline) across desktop and WebGPU browsers, while **never capping desktop
  hardware to WebGPU limits**: Tier 1 automatically scales desktop GPU device limits, memory pools,
  thread pools, and visual quality from host capabilities (constraining budgets only on explicit
  Web/Wasm profiles), and Tier 2 permits opt-in desktop-only extensions (such as bindless shader
  resources, hardware ray tracing, or native SDKs) that report clear diagnostics during
  `nara build export --target web`.
- **Scale ecosystem through modular seams, not core bloat.** Keep the core VM-free and
  dimension-independent. Support third-party plugins, importers, editor extensions, and optional
  scripting languages through compile-time Rust plugins and capability-scoped runtime schema seams
  rather than an unstable native dynamic ABI.
- **Qualify every target with evidence.** Develop for Windows, Linux, macOS, and WebGPU browsers,
  backing release claims with automated replay, visual capture, and platform verification records.

## Delivery through Wave 79

The Wave 79 integration targets Fret `7dce43bf` (Plans 47 and 48), Dockspace `0.9.0`,
Dopesheet `0.3.0` and Baozi `0.2.2` on Rust `1.100.0` with one crates.io
`wgpu = "=30.0.2"` identity per lockfile.

- **Shipping and simulation.** `ExportPreset` resolves to `ResolvedExportProfile` through
  cook and export. Cooked `NM3S` custom 3D shaders load without runtime reflection.
  `InputContextLayer`, tiled `OffMeshLink3d` with selective invalidation and rollback parity,
  the `RollbackCompatibility` audit and `AssetResidencyTracker` with automatic eviction
  support predictable gameplay under load.
- **Authoring.** `SubStates`, `ComputedStates`, `set_parent_in_place` and parameterized
  `PrefabSpawnBuilder` support reusable scenes. The 2D pipeline cooks `.aseprite.json`,
  `.tmj` and `.ldtk` projects and supports world-space `Text2d` and GPU `TileAnimation`.
  `nara_window` and `nara_ui` exchange AccessKit updates and actions. Five large source files
  were split into modules under the required dependency depth limit of seven edges.
- **Presentation and verification.** `FeaturePipeline` accepts fullscreen, geometry and
  compute passes. `RenderGraphInspection`, typed `Material2d` setters and `MultiMesh`
  `edit_batch` telemetry expose rendering decisions and costs. `ShadowFilterMode::Pcss`,
  `DetailLayer3d` surface detail and `nara_audio::MusicDeck` support changing conditions
  in a scene. Compare `ghibli_seasons` and `tideport` against their own fixed-hardware
  baselines using frame times and `nara_shot` SSIM, PSNR and image heatmaps.

| Waves | What developers can now do |
| --- | --- |
| 74–75 | Run cancellable editor jobs, audit rollback admission against fixed checkpoints, plan schema migrations and track asset readiness across dependencies. |
| 76–77 | Extend panels and Inspector fields through public APIs, as the Loot plugin demonstrates. Preview scene reload impact per instance, layer settings and freeze extracted render data before GPU preparation. |
| 78–79 | Exercise rollback, transparent rendering and save continuity in the Gallery with `rollback_arena_2d`, `lantern_citadel_3d` and `tideport`. The Wave 78B/78C audit guided fixes to the editor, runtime, asset handling, rendering and save migration. |

## Measures

- **Edit-to-result latency** tracks median and 95th-percentile turnaround for hot-reloaded data,
  shader, and material tweaks, incremental Rust logic edits, and structural changes.
- **Agent verification closed loop** measures end-to-end headless inspection, structured
  diagnostics, offscreen capture, and deterministic replay without manual GUI interaction.
- **Public API and authoring coverage** tracks how much of both reference games and the editor
  workflow runs exclusively on public APIs, Undo-safe authoring, and clean-directory export.
- **Runtime and delivery cost** tracks 99th-percentile frame time, memory, steady-state GPU
  allocations, and packaged desktop and WebGPU bundle sizes on identified hardware.
- **Build cost** tracks cold and warm CI time, workspace package count, and maintained source size.

First-party scripting VMs, native dynamic plugin ABIs, and package marketplaces stay outside the
core runtime; optional scripting languages attach as external or opt-in plugins once real projects
exercise the runtime schema seam.

The [architecture overview](docs/architecture/overview.md) owns product boundaries and accepted
ADRs. The [unified engine roadmap](docs/plans/v0.1.0-unified-engine-master-plan.md) owns delivery
order and milestone verification.
