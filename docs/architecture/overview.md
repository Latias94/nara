# Nara architecture

*Write with Rust and AI. Polish visually. Ship lean 2D and 3D games to desktop and WebGPU.*

The [strategy](../../STRATEGY.md) defines the product. The [unified engine roadmap](../plans/v0.1.0-unified-engine-master-plan.md)
tracks delivery and platform qualification. The [v2 verification record](../plans/v2-refactor-master-plan.md)
preserves earlier results.

## Products

- **Standalone games** use a Winit runner and ordered 2D and 3D views over shared window and image
  targets. `nara_ui` mounts hostless Fret documents as window HUDs, offscreen panels, and reverse-Z
  world panels. Desktop delivery loads cooked data. M16 qualifies browser WebGPU delivery.
  `reference-game` (Night Relay) exercises 2D authoring, shipping, and headless simulation.
  `reference-game-3d` (Relay Vault) exercises skinned PBR models, navigation, fixed-step physics,
  spatial audio, Snapshot Play, and standalone export.
- **Native editor** owns visual authoring and launches Play as a supervised standalone game process.
  `nara_editor` runs directly on `fret-host` + `dockspace` `0.11.1` + `fret-ui-assets` (`@fret_ui/studio`),
  sharing one WGPU device with Nara's live zero-copy viewport with zero sibling checkouts.

## Four-Repo Ecosystem

| Repo | Role |
| --- | --- |
| `nara` | Engine, CLI, editor workflow, and both reference games. Rust Edition 2024 with MSRV `1.100.0`. |
| `baozi` | Authoring-only GLB, glTF, VRM, OBJ, PLY, and STL import through `nara_import_baozi`. The crates.io dependency resolves to `0.4.0`. |
| `dockspace` | Crates.io `0.11.1` docking model and session engine integrated directly by `fret-host` in `nara_editor`. |
| `fret` | Retained game UI (`fret-base`) and native editor host (`fret-host` + `fret-ui-assets`), pinned together at `f9eb5aa54e171c4e3e78bf4888b13d2296f381a0`. |

## Workspace Ownership

| Layer | Owners |
| --- | --- |
| Core | `nara_core` owns math, linear color, `RenderLayerMask`, `DeterministicRng`, durable IDs, product references, VFS, and diagnostics. `nara_ecs` and `nara_ecs_derive` expose Bevy ECS. `nara_app` owns plugins, schedules, states, fixed steps, tasks, `PauseReasonSet`, `ConfirmedEffectQueue`, `PlatformLifecycleBridge`, and the shared rollback `PresentationCueReconciler`. `nara_telemetry` (`#![forbid(unsafe_code)]`) owns the unified human+AI runtime profiler (`FrameKey`, `SubmissionCorrelator`, `GpuPassTree`, bounded `SpanRecord` pools, `VramLedgerSnapshot`, `HitchAttribution`, `evaluate_budget`, and streaming Chrome Trace). |
| Data and scenes | `nara_reflect` and `nara_reflect_derive` own `Schema`, `SchemaValue`, native Schema field operations, `Enum`/`Set`/`Bitmask` shapes, and wire-only Postcard v1 hashes. Reflection uses source identities from `nara_core` and has zero `nara_asset` dependencies. `nara_scene_data` owns transforms, scene and prefab authoring, and built-in component schemas. `nara_scene` owns cooked scene and prefab loading. `nara_animation` owns property and skeletal clips, pose processing, retargeting, graphs, tweens, and timelines. `nara_render_data` owns GPU- and window-free shared and 2D rendering authoring components and schema registration, while `nara_render_data_3d` owns 3D-only rendering authoring components, PBR view extraction, and 3D schema registration (excluded from `2d`, `full-2d`, `nara_ui/runtime`, and `nara_cook/2d`). |
| Assets | `nara_asset` re-exports the asset API and orchestrates runtime sources, loaders, publication and reload. `nara_asset_core` owns handles, stores, catalogues and suffix rules. `nara_asset_npak` reads archives and manifests with `cooked-portable` or `cooked` and adds native writers with `write`. `nara_asset_formats` owns domain values, optional media codecs, and portable sidecar and importer APIs. `nara_asset_authoring` owns native scans, file watching, project imports, and the cook cache. |
| Game content and saves | `nara_content` owns localization and typed game tables. `nara_narrative` is an opt-in crate owning pure-data dialogue graphs (`NDLG` v1), quest catalogs (`NQST` v1), rollback-safe narrative runtime state, and `NSAV` v1-compatible snapshots (excluded from default shipping profiles). `nara_save` stores `NSAV` v1 checkpoints from plain `Schema` values. All three are independent of `nara_scene`. The facade exposes them through `nara::content`, opt-in `nara::narrative`, and `nara::save`. |
| Simulation and I/O | `nara_input` owns actions and replay. `nara_net` provides GPU-, window-, Fret-, and `web-sys`-free multiplayer networking over `reelback 0.2.0` (`SchemaTable` typed replication, Mode A `ArenaHost` rollback, Mode B `AuthorityHost` + `AuthorityCutV1`, Mode C `RelayHost`, chunked bulk `reelback-udp`, presentation-only `VisualSmoothing2d/3d`, `NARA_PORTABLE_V1` checkpoints, and headless `SyncTest`). `nara_physics2d` and `nara_physics3d` integrate Rapier and optional Baryx 0.7.0 backends (plus opt-in `reelback` single-world `BaryxHost2d/3d` CoW bridges) and share contacts through `nara_physics`. The opt-in `baryx-afterpose` feature exposes a borrowed Afterpose spatial query for the active Baryx world. The `ragdoll` feature adds physical skeletons to `nara_physics3d`. `nara_ai` is an opt-in `#![forbid(unsafe_code)]` crate integrating `krisix 0.1.0` (Core, Spatial, HTN, Crowd) with rollback leases, `simulation_digest()` / atomic `settle_and_publish()`, `NSAV`-compatible snapshots, bounded observation, and presentation-only overlays (excluded from stock shipping profiles). `nara_nav` owns 2D and 3D deterministic pathfinding, dynamic tiles, `NavIsland`, `hodox-avoid` ORCA steering, and CoW rollback over `hodox 0.3.0` (`HODXBN v1` assets and `HODXCP v2` portable checkpoints). `nara_audio` owns playback, spatial audio, streams, and buses. Its `occlusion-3d` feature samples the committed collision world. `nara_video` (`#![forbid(unsafe_code)]`) owns pure-`std` streaming video state, bounded EBML/WebM demuxing, A/V clock sync, and pluggable decoders (`NVID v1`, `NVI0`). `nara_platform` (`#![forbid(unsafe_code)]`) owns SDK-neutral `!Send` `PlatformHost`, achievements outbox, 3-way `NSAV` cloud sync reconciliation, overlay pause, and lobby seams with `MockPlatformAdapter`. `nara_window` owns Winit. |
| Rendering and UI | `nara_render_shaders` is a zero-dependency crate publishing the shared core and post WESL root via Cargo `links`. `nara_render_frame` owns GPU- and window-free CPU frame, view, target, presentation, material, and debug-draw contracts. `nara_render_settings` shares GPU-free camera post-processing settings between scene authoring and rendering. `nara_render_core` owns the shared WGPU device, graphs, caches, GPU readback, HDR/bloom `SceneComposite`, and leases (excluding `winit` and host presentation). `nara_render_host` owns desktop/WebGPU window presentation, swapchain surfaces, `OffscreenRunner`, and PNG encoding. `nara_post_process` owns shared 2D/3D stock post-process passes (FXAA, color grading, selection outline) and custom fullscreen materials (`PostProcessPlugin`). `nara_render_2d` extracts flat views and owns materials and draw passes. `nara_render_3d` owns 3D camera/draw extraction, GPU-driven Hi-Z/LOD/shadow culling, IBL baking and specular cubemap caches, screen lighting, exposure, selection masks, FullPbr packing, OIT compositing, reflection probes, and pass recording. `nara_camera_rig` owns 2D and 3D tracking, virtual cameras, and viewport-scoped controls without depending on `nara_render_2d` or `nara_render_3d`. Both renderers consume the same Camera, presentation poses and shot overrides from `nara_render_data` and `nara_render_frame`. `nara_picking` owns both dimensions' scene queries and uses CPU snapshots of submitted sprites and meshes from `nara_render_frame`. Both crates exclude GPU and native-window backends. `nara_material_derive` supplies typed material layouts. `nara_ui` connects retained Fret UI to ECS, assets, input, `FrameImage` external textures, and render targets. `nara_ui_derive` generates typed `UiBindable` bindings. `nara_video_render` owns build-time WESL YUV->RGB conversion, `VideoTexture` (`PersistentImageProducer`), and `VideoCutscenePass`; `nara_video_web` owns the zero-`web_sys_unstable_apis` browser WebCodecs bridge. |
| 3D world and effects | `nara_world_3d` simulates and renders terrain, foliage, water, and atmosphere. `nara_gi_3d` owns diffuse lighting probes and screen-space contact shadows. `nara_vfx_3d` owns particles, billboards, ribbons, and projected decals. |
| Game facade | Root `nara` exposes `DefaultPlugins` and `prelude`. Games can explicitly install AtmosphereMusicPlugin with AudioPlugin and CameraRigPlugin. It samples mapped volumes at the designated player or listener in Last and queues state changes for the next bar. The facade has a 2,000-line limit (1,500-line measured target). |
| Workflow and verification | `nara_manifest` owns `nara.toml`, project paths, and bitmask labels. `nara_cook` owns Schema discovery, `ToolDescriptorCache`, source preview, Cook, and Export. `nara_bake_lighting` owns CPU lightmap and irradiance probe baking. `nara_nav_bake` owns navigation geometry and recipe baking. `nara_project` coordinates project creation, inspection, `dev_session`, MCP, capture, and unified `workflow::replay`. `nara_cli` builds the `nara` binary. `nara_shot` builds the `nara-shot` GPU helper from `tools/nara_shot`. `nara_dev_protocol` owns the supervised development channel, Editor Control IPC transport, and verification DTOs. `nara_import_baozi` adapts Baozi. |
| Editor core | `nara_editor_core` is the single headless, UI-framework- and GPU-free editor engine owning project and scene state, `DocumentLock`, selections, edit transactions, Undo, Inspector drafts, Dopesheet animation timelines and flipbook authoring, 2D/3D viewport picking and gizmo gestures, Supervised Play and Live Edit, Editor Control IPC, Spatial AI queries, and the proposal queue. It depends on lean `nara_cook` schemas without pulling `nara_project` or runtime `syn`. |
| Editor rendering and shell | `nara_editor_viewport_wgpu` owns offscreen rendering, preview scene and asset preparation, GPU telemetry, and readback. `nara_editor_gizmo` draws world-space overlays. `nara_editor` owns the Fret and Dockspace workbench, native input, shared-device recovery, zero-copy texture presentation, and `--verify`. |

## Sprite animation and atlases

The facade exposes CPU sprite playback through `nara::sprite_anim`. Both dimensions share
`nara_sprite_anim` clips, texture regions, frame layouts, sockets and the NSAN codec. Its
runtime samples virtual and fixed clocks into `SpriteFrameState`. Scene hydration also works
without a renderer. `SpriteAnimationPlugin` has one identity across profiles. The optional
`SpriteAnimation2dProjectionPlugin` projects only entities sampled in the current stage and
restores projected fields on rollback. Only authoring enables the RON codec.

Cook creates missing sidecars for flipbooks, Aseprite sheets and their companion images.
Both Cook and Export include indexed sprite and map sources as automatic delivery roots.
Export leaves source sidecars untouched. Capture follows only its requested roots.
Aseprite sheets emit NSAN and a named atlas.
Only 2D Cook registers Tiled and LDtk maps. The native Cook crate alone uses `tex-packer-core` and `tex-packer-layout`
with default features disabled for upright, synchronized sprite pages and optional convex hulls.
UVs start at the top left. Mesh positions use pivot-relative source pixels with Y down.

Dependencies point inward toward the headless core. `nara_render_data` (shared/2D) and
`nara_render_data_3d` (3D-only) sit above `nara_scene` and stay excluded from `headless`, while
flat/2D profiles (`2d`, `full-2d`, `nara_cook/{2d,schema-2d}`, `nara_camera_rig/{2d,schema-2d}`,
`nara_ui/runtime`) exclude `nara_render_data_3d` entirely. `nara_scene_data` owns the shared prefab target bindings.
`nara_camera_rig` reads timeline cuts from `nara_animation`. Cook can use Spade to bake animation
blend spaces, and `nara_animation/runtime` loads them without Spade or RON.

`nara_editor_core` stays free of WGPU, Winit, UI frameworks, `nara_project`, and runtime `syn`.
It unites documents, Dopesheet animation timelines, flipbook editing, headless 2D/3D viewport
interactions, Supervised Play, and Editor Control IPC behind one pure-Rust API. Proposal
acceptance validates staged consumer projections before publishing the edit, and a promoted gizmo
records acceptance after the document gesture commits. On Unix and Windows, scene and animation
saves share its advisory `DocumentLock` across atomic file replacement. The WGPU viewport provides
device setup, offscreen rendering, and readback as a standalone library; its `scene-preview`
feature adds the authoring preview scene and overlay passes. The shell keeps each offscreen output
leased while Fret can sample it. See the [integration notes](baozi-and-fret-integration.md) for
Baozi and Fret.

`headless,physics-2d` and `headless,physics-3d` run fixed-step Rapier without input, windows, or
rendering. Add `replay` for fixed input recording and playback. `DefaultPlugins` builds its bridges
in dependency order when their prerequisites are active in the app or the same plugin batch.

Each renderer compiles stock WESL from its own `shaders/` tree with `nara_shader_build` and ships
validated WGSL. `nara_render_shaders` publishes shared core and post WESL roots via Cargo `links`
(consumed via direct normal dependency). `nara_pbr_shader` owns the GPU-free PBR material contract,
`nara_post_process` owns shared 2D/3D stock post-process passes (`POST_EFFECTS`), and
`nara_post_process_3d` owns 3D-specific passes (TAA, SSR, motion blur, depth of field). The 2D, 3D,
and world renderers own their draw passes.

Build the command line with `cargo build --locked -p nara_cli --bin nara` and the capture helper with
`cargo build --locked -p nara_shot --bin nara-shot`. `nara capture scene -o frame.png` dispatches the version-matched helper as a child
process. The shipping profiles exclude project tooling.

`nara_cook` supports `2d`, `3d`, and `baozi-importer`. `2d` cooks 2D schemas, sprite shaders, and
`.nav2d.ron` recipes through `nara_nav_bake/2d` without Rapier 3D, Recast, or the PBR shader crate.
`3d` cooks 3D schemas, PBR shaders, pipeline manifests, and `.nav3d.ron` recipes through
`nara_nav_bake/physics-3d`. Each configuration validates its corresponding cooked navigation kind.
Standalone tools can use `nara_nav_bake/3d` for Recast without Rapier. The facade's
`nav-bake-2d` and `nav-bake-3d` features expose the corresponding APIs through `nara::nav::bake`.

At runtime, `nara_nav/2d` uses `hodox-grid` with empty features. `GridNav2d` applies tilemap edits
through `update_tilemap_region` and `rebuild_tilemap`. For a streamed map, call
`PartitionedGridNav2d::update_tilemap_region` once for the whole partition so clearance crosses
seams before the navigation consumer acknowledges the edit. Use `edit_chunk` for local changes.
A local grid restore advances its host revision once. A partition restore rewinds the committed
chunks, ownership and revision together. Restore the tilemap log separately when rewinding edits.

`GridNav2d::compile_nav_mesh` builds a uniform-cost surface for one traversal mask. For authored
areas, axial hex maps, or incremental seam replacement, use `nara_nav::hodox_cook` and mount the
result with `NavMesh2dAsset::from_bundle` or `mount_bundle_2d`. These runtime paths require no
Spade. The [Gate B tilemap tests](../../tests/hodox_gate_b/tilemap.rs) exercise both mesh modes,
transactional seam updates and checkpoint recovery.

A grid from `RerecastTileBaker::bake_initial` carries its
`NavTileBaker` source.
`TiledNavMesh3dPlugin` dispatches the grid's rebakes and manages their publication and rollback.

An archive inspector can use `nara_asset_npak` with `nara_asset_core`. Both the archive reader and
`nara_asset_authoring/authoring` scans work without `image` or `block_compression`. The facade's
`authoring` feature exposes in-memory metadata, RON parsing, and importer contracts on native and
Wasm targets. Native file scanning, project import I/O, and cook caching use `nara_asset_authoring`.
Standalone `hot-reload` enables image import and file notifications. Shipping profiles and Wasm
exclude `nara_asset_authoring`.

Cook reads authoring files and product dependencies through the canonical `nara_asset_core` suffix
table, reuses verified import bundles from the project-local `NIC1` cache
(`nara.import-cache.codec.v1` / `nara.cooked-products.v1`), and writes cooked payloads into NPAK
v1. Built-in `NpakEntryKind` tags `1..=37` are deliverable (`Raw` tag `5` is checked against
archive size bounds; tag `37` carries deferred uncompressed `NVID v1` video streams; typed tags carry format-specific delivery validators). The cooked UI
document (`NUID`) and cooked UI atlas (`NUIA`) carry typed resource links. The runtime loads the
same cooked product interfaces from archives and from development mounts.

`full-2d`, `full-3d`, `nara_ui/runtime`, and shipping reference games mount verified `.fretb`
images with zero Fret compiler or syntax dependencies. `dev-2d` and `dev-3d` enable `ui-source`
for source editing. `ui-authoring` adds the Cook importers and asset links.

## Accepted Decisions

| ADR | Contract |
| --- | --- |
| [ADR-001](adr/ADR-001-workspace-and-dependency-law.md) | Workspace ownership, ecosystem dependencies, and shipping profiles |
| [ADR-002](adr/ADR-002-ecs-app-spatial-and-audio.md) | ECS, app lifecycle, fixed simulation, input, and replaceable subsystems |
| [ADR-003](adr/ADR-003-shared-gpu-rendering-and-color.md) | Shared GPU, render graph, shader modules, and color |
| [ADR-004](adr/ADR-004-schema-scene-prefab-and-cook.md) | Schema, deterministic authoring, cooked formats, and saves |
| [ADR-005](adr/ADR-005-asset-identity-and-hot-reload.md) | UUID identity, import cache, hot reload, and save conflicts |
| [ADR-006](adr/ADR-006-project-workflow-and-supervised-play.md) | Project workflow, supervised Play, native dev channel, and delivery |
| [ADR-007](adr/ADR-007-unified-ui-and-editor-architecture.md) | Hostless game UI, editor ownership, and direct Fret and Dockspace integration |
| [ADR-008](adr/ADR-008-agent-tooling-and-verification-contract.md) | Read-only inspection, machine diagnostics, capture, and replay |
| [ADR-009](adr/ADR-009-modular-plugins-and-runtime-seams.md) | Plugins, editor descriptors, runtime capabilities, and scripting seams |
| [ADR-010](adr/ADR-010-unified-spatial-and-hd2d-architecture.md) | Unified affine hierarchy, optional planar painter order, origin domains, and spatial handoffs |
| [ADR-011](adr/ADR-011-ai-native-runtime-cli-and-creation.md) | AI-native runtime sessions, CLI discovery, MCP diagnostics, transactions, and composable creation |
| [ADR-012](adr/ADR-012-workspace-layout-and-caches.md) | Unified 3-tier `.nara/{derived,local,run}/` layout, L1/L2 Shared DDC, and `NPLC v1` pipeline caches |
| [ADR-013](adr/ADR-013-nested-prefabs-and-world-streaming.md) | Nested prefabs, sparse baselines, `KeyedListPatch`, and off-world budgeted partition streaming |
| [ADR-014](adr/ADR-014-vfx-lit-decals-and-offline-graphs.md) | Clustered Lit PBR Decals, next-gen 3D VFX, Froxel noise fog, offline graphs, and effect PSO prewarm |
| [ADR-015](adr/ADR-015-deterministic-ai-integration.md) | Opt-in `nara_ai` (`krisix 0.1.0`), hardened rollback coverage, zero-`krisix` editor overlays, and pragmatic determinism |
| [ADR-016](adr/ADR-016-reelback-multiplayer-integration.md) | `reelback 0.2.0` multiplayer unification, single-world `BaryxHost2d/3d`, atomic AI settlement, and 3-mode vertical slice |
| [ADR-017](adr/ADR-017-production-audio-ui-input-lifecycle.md) | Zero-`unsafe` Kira main-track Audio DAG, `PresentationCueReconciler`, game-grade UI/input, `LifecycleStateMachine` SSOT, and causal observe |
| [ADR-018](adr/ADR-018-runtime-profiler-video-and-platform-seams.md) | Unified human+AI runtime profiler (`nara_telemetry`), license-safe Wasm-ready video (`NVID v1`), and SDK-neutral platform/cloud-save seams |
| [ADR-019](adr/ADR-019-deterministic-gameplay-middleware.md) | Deterministic gameplay middleware for fixed-tick combat, effects and interactions |
| [ADR-020](adr/ADR-020-dynamic-2d-geometry-and-spine2d.md) | Dynamic 2D geometry streams and the opt-in Spine 2D bridge |
| [ADR-021](adr/ADR-021-unified-font-and-text-architecture.md) | Portable font identity, shared shaping, hybrid glyph residency and segmented delivery |
| [ADR-022](adr/ADR-022-cross-platform-gpu-contract-and-budget-tiers.md) | Independent GPU shader contracts and render budgets, host overrides and admission |
| [ADR-024](adr/ADR-024-dual-resolution-and-temporal-upscaling.md) | Per-view resolution, temporal reconstruction, rollback, fusion and native adapters |

The first nine ADRs are a one-time pre-`v0.1.0` clean-slate consolidation (previous `ADR-007` and
`ADR-008` merged into `ADR-007`; previous `ADR-009` became `ADR-008`; previous `ADR-010` became
`ADR-009`, with the prior ten-file set preserved in Git history through commit `8908866`). From
`v0.1.0`, accepted ADR text is immutable; record a changed decision in a new ADR with `Supersedes`
and update the previous ADR's status to point to it.

## Extension Seams

- One `SpatialPlugin` publishes `Transform` into affine `GlobalTransform` values for 2D, 3D, and
  combined apps. Planar consumers project the XY affine basis, preserving reflection and shear.
  Optional `RenderOrder2d` controls painter ordering independently of geometric translation Z;
  only its `sub_order` accumulates over the hierarchy. `OriginExempt` marks an independent
  coordinate domain. Register scene producers in `SpatialSet::StartupSetup` and readers in
  `SpatialSet::StartupReady`; use the shared fixed, frame, and Extract handoffs in ADR-010.
  `RenderGraph` schedules declared resource dependencies and reuses transient storage. The renderer
  shares frame capture and accepts overlays through `RenderPassRegistry`.
- `nara_core::AssetId` identifies persistent source UUIDs. `AssetProductRef` identifies a product
  from that source. `Handle<T>::id()` returns a `nara_asset::AssetHandleId` for the runtime slot.
  Importer registries and target-aware Cook admit new storage, remediation, and compression profiles.
  Canonical `FieldPath` access drives Inspector editing, prefab overrides, and property animation.
- Headless fixed steps, deterministic replay, and offscreen capture support dedicated servers, CI,
  and agent workflows. See [ADR-008](adr/ADR-008-agent-tooling-and-verification-contract.md).
- Pragmatic determinism: authoritative simulation crates keep internal bit-determinism under CI,
  default single-player gameplay APIs stay zero-tax, and rollback/multiplayer games opt into
  `FixedCheckpoint`, `RollbackCoverage`, and deterministic replay checks. See
  [ADR-015](adr/ADR-015-deterministic-ai-integration.md).
- Opt into `nara_gameplay` for fixed-tick combat, effects and interactions. Cook loads
  `.gameplay.ron` with `nara_cook/gameplay`. Strict rollback worlds inject the validated
  catalog and register a portable participant for `nara.gameplay.state.v1`. The host owns
  presentation and confirmed delivery, and starts fresh ledgers on save reload. See
  [ADR-019](adr/ADR-019-deterministic-gameplay-middleware.md).
- `App::step_fixed` polls scene switches, partition streaming, and saves before simulation. A
  rollback snapshot can preserve the prefab ID generator through `SceneManager::prefab_instance_rng`.
  Resolve `SceneEntityRef::Local` within its scene instance and use `SceneEntityRef::Runtime` for
  direct world entities.
- `Schema` metadata and `EditorRegistry` power typed authoring. Explicit runtime capability grants
  and typed actions support live inspection and optional scripting. See [ADR-009](adr/ADR-009-modular-plugins-and-runtime-seams.md).
- The editor core, world-space overlays, and pure Rust interaction models keep the shell replaceable.

The [Design Kit v0.4](../design/editor-reference/README.md) is the visual and interaction reference.
Its historical document links belong to the v0 baseline.
