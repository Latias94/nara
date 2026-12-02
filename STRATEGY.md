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
  spatial audio, snapshot Play, and standalone export.
- **Deliver a lean visual workflow.** Build a standalone Fret and Dockspace editor with live 2D
  and 3D viewports, schema-driven authoring, look-dev overrides, and supervised Play with live
  runtime inspection for external Rust projects.
- **Keep shipping games small and independent.** Exclude editor tooling, authoring parsers, and
  development protocols from shipping binaries. Use one lean runner for games and compile the same
  game profiles cleanly to native desktop and WebGPU browsers.
- **Scale ecosystem through modular seams, not core bloat.** Keep the core VM-free and
  dimension-independent. Support third-party plugins, importers, editor extensions, and optional
  scripting languages through compile-time Rust plugins and capability-scoped runtime schema seams
  rather than an unstable native dynamic ABI.
- **Qualify every target with evidence.** Develop for Windows, Linux, macOS, and WebGPU browsers,
  backing release claims with automated replay, visual capture, and platform verification records.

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
