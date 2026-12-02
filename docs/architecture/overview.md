# Nara architecture

Nara builds a Rust-first 2D and 3D game engine with a standalone game runtime and a separate editor.
This overview describes the current implementation. The [unified engine roadmap](../plans/v0.1.0-unified-engine-master-plan.md)
covers WebGPU export, adoption of Fret in games, and the Fret and Dockspace editor. The
[v2 verification record](../plans/v2-refactor-master-plan.md) preserves the earlier qualification results.

## Products

- **Game** runs on Winit with ordered 2D and 3D views drawing into shared window and image targets.
  Registered overlays load the target after compositing. `nara_ui` mounts hostless Fret documents
  as window, image, and reverse-Z world overlays. Shipping games run independently of editor
  tooling, `fret-host`, and Open-GPUI. Night Relay
  qualifies 2D authoring and delivery, and Relay Vault qualifies a code-first 3D game built
  around cooked assets and fixed simulation.
- **Editor** currently uses Open-GPUI Mode A for desktop windows, events, IME, AccessKit, and floating
  `dockspace` panes. A single WGPU device and queue serve the UI and Nara viewport passes. The
  editor imports pooled viewport textures without copying them. The standalone game launched by Play
  runs in a supervised process with its own runtime. The current shell is frozen until its
  replacement in M15.

## Workspace ownership

| Layer | Owners |
| --- | --- |
| Headless core | `nara_core` owns math, linear color, durable identity values, VFS, and diagnostic data. `nara_ecs` exposes Bevy ECS. `nara_app` owns plugins, schedules, game states, fixed steps, task pools, and runtime diagnostics. `nara_reflect` and its derive crate own Schema and field access. `nara_asset` owns typed asset storage, loading, and hot reload. `nara_scene` owns 2D and 3D transforms and the source scene table. |
| Game runtime | `nara_input` owns physical input, action mapping, and fixed replay. `nara_render_core` owns render graphs, frame capture, WGPU devices, GPU caches, HDR compositing, and output leases. `nara_render_2d` owns 2D cameras, materials, sprites, animation, and tilemaps. `nara_render_3d` owns 3D cameras, mesh instances, PBR materials, skinning, lights, and scene pointer queries. Fret owns the UI tree, layout, text, widgets, and paint extraction. `nara_ui` connects Fret documents to Nara input, assets, ECS bindings, and shared render targets. `nara_audio` owns playback, spatial audio, streams, and mixer buses. `nara_physics2d` and `nara_physics3d` own their Rapier integration and share collision messages through `nara_physics`. `nara_nav` owns walkable 3D surfaces, pathfinding, and steering. `nara_window` owns the standalone Winit runner. |
| Game facade | Root `nara` exposes `DefaultPlugins` and `prelude` with a target of fewer than 1,000 lines. |
| Workflow and editor | `nara_project` owns the `nara` CLI, Schema discovery, supervised Play, Cook, and Export. `nara_import_baozi` provides authoring-side model import. `nara_editor_core` owns synchronous editing, selection, gestures, Undo, drafts, and registry. `nara_editor_gizmo` draws world-space overlays. `nara_editor_viewport` passes Nara's leased texture to Open-GPUI. `nara_editor` owns the docked shell and its Design Kit styling. |

Dependencies point inward toward the headless core. The [workspace ADR](adr/ADR-001-workspace-and-dependency-law.md)
governs package counts and dependency checks. The [Open-GPUI package table](../plans/v2-refactor-master-plan.md#open-gpui-packages)
lists the six framework packages. The [integration notes](baozi-and-fret-integration.md) record
the Baozi import and Fret overlay contracts.

Cook writes v1 payloads into NPAK v1 archives. The project-local `NIC1` cache stores complete
import bundles with their dependency manifests.

## Accepted decisions

| ADR | Contract |
| --- | --- |
| [ADR-001](adr/ADR-001-workspace-and-dependency-law.md) | Workspace, dependencies, and budgets |
| [ADR-002](adr/ADR-002-ecs-app-spatial-and-audio.md) | Bevy ECS and tasks, fixed updates, transforms, input, and audio |
| [ADR-003](adr/ADR-003-shared-gpu-rendering-and-color.md) | Shared device, rendering passes, texture ownership, and color |
| [ADR-004](adr/ADR-004-schema-scene-prefab-and-cook.md) | Schema, RON scenes and prefabs, and cooked formats |
| [ADR-005](adr/ADR-005-asset-identity-and-hot-reload.md) | UUID sidecars, asset sources, and hot reload |
| [ADR-006](adr/ADR-006-project-workflow-and-supervised-play.md) | CLI, external project Schema discovery, Play, and Export |
| [ADR-007](adr/ADR-007-editor-architecture-and-ui-seam.md) | Editor ownership and UI integration boundaries |
| [ADR-008](adr/ADR-008-game-ui-and-future-convergence.md) | Game UI and criteria for adopting it in the editor |
| [ADR-009](adr/ADR-009-agent-tooling-and-verification-contract.md) | Agent tooling, headless inspection, and verification contract |
| [ADR-010](adr/ADR-010-modular-plugins-editor-extensions-and-scripting-seams.md) | Modular plugins, editor extensions, and optional scripting seams |

## Extension seams

1. `Transform3d` uses the shared scene hierarchy and supplies world poses to 3D rendering and simulation.
2. `RenderGraph` schedules declared resource dependencies and reuses transient storage. Renderers
   share frame capture and register overlays through `RenderPassRegistry`.
3. Canonical `FieldPath` access drives Inspector editing, prefab overrides, and property
   animation today, and anchors the opt-in runtime schema capabilities in
   [ADR-010](adr/ADR-010-modular-plugins-editor-extensions-and-scripting-seams.md).
4. UUID asset identity, importer registries, and target-aware cooking allow additional storage,
   remediation, and compression profiles.
5. Headless fixed steps, deterministic replay, and offscreen image capture support dedicated
   servers, automated CI verification, and the agent tooling contracts in
   [ADR-009](adr/ADR-009-agent-tooling-and-verification-contract.md).
6. `Schema` metadata and `EditorRegistry` power typed authoring today, while
   [ADR-010](adr/ADR-010-modular-plugins-editor-extensions-and-scripting-seams.md) governs
   opt-in runtime capabilities, typed action descriptors, optional scripting plugins, and
   editor extensions.
7. The editor core, pure Rust interaction models, world-space overlays, and game UI let the editor
   shell evolve independently of the domain logic.

The [Design Kit v0.4](../design/editor-reference/README.md) is the visual and interaction reference.
Its links to historical Nara documents resolve in the v0 tag.
