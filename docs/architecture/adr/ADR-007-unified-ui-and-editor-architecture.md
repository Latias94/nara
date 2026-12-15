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
  `fret-wgpu` at `56bd932db0e80865a70105b5b4e741db141e17be`. Shipping uses the hostless
  `.fretb` runtime with zero `fret-host`, `fret-compiler`, or `fret-syntax` dependencies.
  `ui-source` enables in-process source editing in `dev-2d` and `dev-3d`. `ui-authoring`
  adds the Cook and project-watch importers.
- `UiSurfaceMode` supports `ScreenOverlay`, `Offscreen`, and `WorldSpace3d`. Window HUDs and
  image panels load final color with `LoadOp::Load`, including zero-camera window overlays.
  World panels can read the current view's reverse-Z depth with `GreaterEqual`. All share
  the game's device and queue.
- Publish window hit geometry and IME state after the matching frame presents. Route unconsumed
  input to game actions. Retain text composition, caret, and focus when a validated UI update
  permits it. Apply window safe-area insets and route rumble to the activating controller.
- `mount_ui_asset` loads the cooked UI document (`NUID`) and typed resources such as the cooked UI
  atlas (`NUIA`) from NPAK. Cook records host binding names and internal row entries. Development
  reloads settle controller outputs and validate GPU resources on a detached candidate before
  patching the live tree.
  See [Fret integration](../baozi-and-fret-integration.md#fret).

### Editor core and interactions

- `nara_editor_core` owns synchronous typed editing through `EditorSession`, multi-selection,
  orthogonal property state (`PersistentSource`, `EffectiveValue`, `Aggregate`, `Access`),
  precise `value_draft` parsing, `EditorRegistry`, Multi-Lens Outliner queries (spatial tree,
  prefab source, live query), spatial AI annotations/typed proposals (with Wave 4 IPC wire DTOs
  defined in `nara_dev_protocol::editor_ipc`), and gesture-merged Undo.
  Multi-tab Prefab Apply registers only the source prefab `P` and initiating document `A` as a
  paired reversible `TransactionId` (pre-checking open documents and reachable Undo/Redo history)
  while sibling scenes re-expand projections without losing their overrides or local history. I/O,
  imports, builds, and Play run as jobs. The core preserves the BLAKE3 byte baseline and reports
  external edit conflicts. See [ADR-005](ADR-005-asset-identity-and-hot-reload.md).
- `nara_editor_gizmo` provides world-space 2D and 3D overlays (including per-`RenderViewId`
  Reverse-Z spatial diff primitives). `EditorOverlayPass` draws grid, colliders, selection
  outlines, and gizmos. Nara owns CPU picking and interaction state. The shell owns screen-space
  controls, focus, keyboard contexts, and OS pointer capture.
- Give text editing priority within its context and scope viewport shortcuts to viewport focus.
  Commit one Undo action per drag and cancel it on Escape or focus loss. Drag asset and entity
  IDs across panels and preview placement before committing. Keep `jellyflow-core`, Design Kit
  tokens, and interaction models shell-independent. Future Dialogue Graph edits use the same
  document and Undo path.

### M15B shell and viewport contract

- Use `fret-host` for native windows and `fret-ui-studio` for editor controls. `fret-host`
  integrates `dockspace` `0.1.0` directly for splits, tabs, drag previews, drop targets, tear-off
  floating windows, close confirmation, and JSON layout persistence at `.nara/editor-layout.json`.
- Nara owns cross-platform GPU epoch creation, callback arbitration, and device recovery;
  `fret-host` exposes its required features/limits, delivers window/DPI/occlusion/focus/capture
  events, atomically reconfigures surviving window surfaces on recovery, and reports the sampled
  `ExternalTexture` revision on presentation so picking never pairs new geometry with stale frames.
  Register zero-copy viewport textures with `ExternalTextureDesc::with_owner` backed by
  `Arc<WgpuImageOutput>`. Submit the producer before sampling on the shared queue; hold leases
  through verified consumer retirement.
- Reuse the last usable image when the pool is busy. Tick live viewports independently of idle
  chrome. Reuse retained UI geometry when only its image changes. Tie picking and camera state to
  the image registration, window geometry, and successful presentation that made the view visible.
  Rebuild device-bound resources after device loss while preserving the document, camera,
  selection, and Undo history. Supervised Play runs separately through [ADR-006](ADR-006-project-workflow-and-supervised-play.md).
- Keep the M15 native qualification gates for multilingual bidirectional and CJK editing with
  IME preedit, 10,000-row virtual lists at 120 FPS with stable scroll and focus, viewport-aware
  nested menus and popups with nested focus management and focus restoration on close, incremental
  AccessKit sync, and floating windows with mixed-DPI behavior at least as capable as the current
  shell. The [roadmap](../../plans/v0.1.0-unified-engine-master-plan.md) tracks the upstream Plan
  13 and direct docking prerequisites.

### Frozen Open-GPUI integration

- Open-GPUI Mode A owns peer top-level windows, native events, IME, AccessKit, clipboard, drag and
  drop, and floating panes. The frozen `nara_editor` and `nara_editor_viewport` live in a
  standalone workspace tied to a sibling Open-GPUI checkout. Their frozen lockfile captures the
  earlier v2 baseline (Bevy ECS `0.20.0`, WESL `0.3.2`, and Git-sourced `dockspace`) and is not
  re-resolved against current main-workspace pins; both crates stay frozen until M15B retires
  them. `gpui_base` supplies unstyled controls and `gpui_docking` adapts the retained docking
  session. `gpui_wgpu` serves Windows, macOS, and Linux, with DirectWrite on Windows and CoreText
  on macOS. Design Kit v0.4 supplies shell styling.
- `SharedWgpuContext` carries the shared device, queue, and `Arc<DeviceErrorState>`. The viewport
  worker submits immutable sprite and overlay packets. `WgpuAtlas::import_image` retains the
  `WgpuImageOutput` owner through sampling. The texture uses `Rgba8UnormSrgb` and
  `RENDER_ATTACHMENT | TEXTURE_BINDING`. The atlas declares sRGB transfer and premultiplied
  alpha for translucent content. An opaque viewport can use straight alpha of one. Chrome uses
  `WgpuSceneColorSpace::SrgbEncoded`. Qualify import and presentation as one color path.
- Keep both crates frozen until M15B. Once Plan 13 and direct docking pass M15A, replace the
  Open-GPUI shell in `nara_editor` and retire all Open-GPUI dependencies and `nara_editor_viewport`.
  The standalone game runner stays on Winit. Retain the [vendored Winit patch](../../../vendor/winit/NARA-PATCH.md)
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
