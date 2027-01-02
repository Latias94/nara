# ADR-007: Hostless Fret Game UI and the Fret and Dockspace Editor

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Games need HUDs and diegetic UI on their own renderer. The native editor needs retained widgets,
accessible text editing, docking, and a live view of the same renderer. The domain model and
the games need to stay usable independently of the editor shell.

## Decision Outcome

### Hostless game UI

- `nara_ui` mounts retained `UiDocument` state on the game thread. Fret owns layout, text,
  interaction, and paint. Nara owns ECS bindings, asset loading and Cook, input, IME, and render
  integration. `presentation-ui` links `fret-base`, `fret-core`, `fret-data`, `fret-render`, and
  `fret-wgpu` at `f9eb5aa54e171c4e3e78bf4888b13d2296f381a0`. Shipping uses the hostless
  `.fretb` runtime with zero `fret-host`, `fret-compiler`, or `fret-syntax` dependencies.
  `ui-source` enables in-process source editing in `dev-2d` and `dev-3d`. `ui-authoring`
  adds the Cook and project-watch importers.
- `UiSurfaceMode` supports `ScreenOverlay`, `Offscreen`, and `WorldSpace3d`. Window HUDs and
  image panels load final color with `LoadOp::Load`, including zero-camera window overlays.
  World panels can read the current view's reverse-Z depth with `GreaterEqual`. All share
  the game's device and queue. Fret checks the granted device limits. The live Nara memory
  budget takes priority over the installed profile, then the adapter recommendation. Public
  and private glyph pages count against the same surface allocation. Only public runs prewarm.
- Publish window hit geometry and IME state after the matching frame presents. Route unconsumed
  input to game actions. Retain text composition, caret, and focus when a validated UI update
  permits it. Apply window safe-area insets and route rumble to the activating controller.
- `mount_ui_asset` loads the cooked UI document (`NUID`) and typed resources such as the cooked UI
  atlas (`NUIA`) from NPAK. Cook records host binding names and internal row entries. Development
  reloads settle controller outputs and validate GPU resources on a detached candidate before
  patching the live tree. Source and cooked documents publish through `MountedBundle`.
  Password editors use string channels with store privacy on the resolved write target.
  See [Fret integration](../baozi-and-fret-integration.md#fret).

### Editor core and interactions

- `nara_editor_core` owns synchronous typed editing through `EditorSession`, multi-selection,
  orthogonal property state (`PersistentSource`, `EffectiveValue`, `Aggregate`, `Access`),
  precise `value_draft` parsing, `EditorRegistry`, Multi-Lens Outliner queries (spatial tree,
  prefab source, live query), gesture-merged Undo, CPU 2D/3D picking and viewport gesture
  controllers, Supervised Play, spatial annotations, and typed proposals over the wire DTOs in
  `nara_dev_protocol::editor_ipc`.
  Multi-tab Prefab Apply registers only the source prefab `P` and initiating document `A` as a
  paired reversible `TransactionId` (pre-checking open documents and reachable Undo/Redo history)
  while sibling scenes re-expand projections without losing their overrides or local history. I/O,
  imports, builds, and Play run as jobs. The core preserves the BLAKE3 byte baseline and reports
  external edit conflicts. See [ADR-005](ADR-005-asset-identity-and-hot-reload.md).
- `nara_editor_gizmo` provides world-space 2D and 3D overlays (including per-`RenderViewId`
  Reverse-Z spatial diff primitives). `EditorOverlayPass` draws grid, colliders, selection
  outlines, and gizmos. `nara_editor_viewport_wgpu` prepares the scene and renders offscreen. The shell owns screen-space
  controls, focus, keyboard contexts, and OS pointer capture.
- Give text editing priority within its context and scope viewport shortcuts to viewport focus.
  Commit one Undo action per drag and cancel it on Escape or focus loss. Drag asset and entity
  IDs across panels and preview placement before committing. Keep `jellyflow-core`, Design Kit
  tokens, and interaction models shell-independent. Future Dialogue Graph edits use the same
  document and Undo path.

### Native `fret-host` + `dockspace` editor shell (M15B)

- `nara_editor` is a workspace member using `fret-host` for native windows, `fret-ui-assets`
  (`@fret_ui/studio`) for editor controls, and direct `dockspace` `0.11.1` integration for splits,
  tabs, drag previews, drop targets, tear-off floating windows, close confirmation, and atomic JSON
  layout persistence at `.nara/local/editor-layout.json`. This workbench retired the Open-GPUI host.
- Nara owns cross-platform GPU epoch creation, callback arbitration (`NaraDeviceErrors` bridging
  `DeviceErrorState` to `GpuDeviceErrors`), and device recovery; `fret-host` negotiates shared
  adapter/device limits, delivers window/DPI/occlusion/focus/capture events, and atomically
  reconfigures surviving window surfaces on recovery. Register zero-copy `Rgba8UnormSrgb` viewport
  textures via `ExternalTextureDesc::from_texture(..., ColorTransfer::Linear, AlphaMode::Premultiplied)`
  with `.with_owner(Arc<WgpuImageOutput>)`, holding leases through verified consumer retirement.
- Reuse the last usable image when the pool is busy. Tick live viewports independently of idle
  chrome. Reuse retained UI geometry when only its image changes. Tie picking and camera state to
  the image registration, window geometry, and successful presentation that made the view visible.
  Rebuild device-bound resources after device loss while preserving the document, camera,
  selection, and Undo history. Supervised Play runs separately through [ADR-006](ADR-006-project-workflow-and-supervised-play.md).
- The standalone game runner stays on Winit. Retain the [vendored Winit patch](../../../vendor/winit/NARA-PATCH.md)
  until a compatible upstream release passes Windows and macOS native checks, including IME and
  wheel events on both, Windows 11 mixed-DPI drag with size overrides, and macOS ISO physical keys.

## Consequences & Trade-offs

- Games and editor share retained UI foundations and a GPU contract. The editor owns native
  window behavior and preservation of authoring state. The shell switch depends on upstream
  qualification and rechecking native editor interaction on each supported platform.
- Same-device images avoid readback and copies. The host must coordinate leases, presentation
  geometry, and device recovery across consumers.

## Considered Options

- **Hostless Fret in games and a directly docked Fret host in the editor**. Accepted because
  games and editor can share retained UI while the native shell owns docking and presentation.
- **Open-GPUI as the `v0.1.0` editor**. Rejected because a second retained UI stack and a sibling
  checkout would keep the editor's widget, input, and GPU integration work separate from Fret.
- **`dear-imgui` as the release shell**. Rejected because the editor needs retained text and
  focus state, CJK IME, accessibility, and styled native workflows across windows.
- **A separate `fret-dock` or `kits/fret-docking` wrapper**. Rejected because `fret-host` already
  owns windows, input, and session lifetime. Direct `dockspace` integration gives those one owner.
- **Cross-process native HWND viewports**. Rejected because foreign windows couple focus,
  DPI, and surface lifetime to Windows IPC. Use a leased texture within the host and supervise
  the independent Play window through the project workflow.
