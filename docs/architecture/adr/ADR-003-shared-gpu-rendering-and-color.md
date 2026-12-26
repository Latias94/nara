# ADR-003: Shared GPU Runtime, Render Graph, WESL Shaders, and Extensions

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

2D, 3D, and UI share GPU targets and resources. Desktop and WebGPU extensions reuse stock
passes with validated hazards, color and coverage.

## Decision Outcome

### Device, frame, and resource ownership

- `nara_render_frame` owns CPU frame, view, target, presentation, material, and debug-draw contracts.
  `nara_render_core` owns `GpuEpoch`, the WGPU callback hub, submission tickets `(GpuEpoch, serial)`,
  caches, GPU readback, `SceneComposite`/bloom, and graphs. `nara_render_host` owns presentation,
  surfaces, `OffscreenRunner`, and PNG encoding. `nara_render_2d` and `nara_render_3d` own cameras,
  materials, and passes (`encase`/Naga); `nara_ui/wgpu` owns HUD encoding.
- Nara owns cross-platform GPU and surface lifecycle (`Starting -> Live -> Lost -> Retiring ->
  Starting / Closed` for devices; `SurfaceDetached`, `ZeroExtent`, `Occluded`, `Ready`, `Closing`
  per window) across desktop, WebGPU, future mobile/console hosts, and the editor. Callbacks only
  enqueue small events and wake the owner; GPU submission and destruction serialize at the owner
  boundary without holding application locks. On device loss, close the old epoch immediately,
  settle pending tickets as failed without fence/index waits, retire resources via RAII, and
  rebuild GPU caches from CPU/re-fetchable products. Cooperating hosts share one `wgpu::Device`,
  `wgpu::Queue`, and the engine callback hub. See [the editor contract](ADR-007-unified-ui-and-editor-architecture.md).
- Present or discard any borrowed `SurfaceFrame` before reconfiguring or releasing its surface, and
  never acquire or configure `Detached`, `ZeroExtent`, `Occluded`, or `Closing` windows so stalled
  surfaces never block healthy sibling windows. Validate pipelines outside frame submission.
- Use one `TextureCache` per renderer (counting format blocks, mips, samples) with tiered
  `PlatformLimitProfile` / `RenderMemoryBudget` scaling (`Desktop` up to 16K/2048/1 GiB vs Wasm
  WebGPU Core). Stream multi-mip `NIMG v1` tail-first via pre-consumer `nara_mip_migrations` with
  commit/rollback symmetry, quarter-mip hysteresis, and `PhysicalImageRevision` bind invalidation.
  `FrameRingBuffer`, `MeshPool`, `ScalarAtlas`, and strip-decoded non-BC uploads enforce tier caps.
- Retain a world-scoped dense instance table and a persistent GPU `DrawData` buffer. Compact
  material slots and upload coalesced dirty ranges once per submission. Destinations share the
  draw buffer and prepare their own visibility lists, outline masks, and frame-image bindings.
  Reuse geometry bind groups while frame-ring binding ranges match. A submission with no 3D views
  releases instance residency. GPU preparation consumes decoded product snapshots by asset ID.

### Graph and render extensions

- Compile one `CompiledRenderGraph` per physical destination. An in-place update writes a new
  logical version and waits for readers of the prior version. Transients with identical descriptors
  alias only across disjoint lifetimes. Keep `COPY_DST` scratch exclusive within a submission
  because queue uploads precede encoded passes.
- `RenderFrameBuilder` groups ordered views by destination and puts image producers before
  consumers. Window and image targets record into one encoder and sample declared frame images
  in the same submission. `StandardMaterial::with_base_color_render_image` binds an RTT through
  the frame-image seam (`frame_image()`) with a declared producer dependency. 2D and 3D
  `extract_views` feed the same ordered view and destination model.
- 2D and 3D plugins declare `RenderViewPass` nodes and attachments. View overlays follow their
  camera before compositing with read-only access to that view's reverse-Z depth (unlike
  `RenderFeature3d`, which receives writable depth). Screen overlays load final color, including
  on desktop windows with no cameras. `RenderPresentationHook` publishes hit geometry after
  matching presentation. Recovery invalidates the geometry and retains input ownership until
  presentation or detachment.
- `Gpu3dPass` publishes `"3d.depth"` and `"3d.normal"` through `shared_transient` only when
  `has_shared_transient_consumer` requests them. The stock path carries no publication work
  without consumers. `RenderFeature3d` draws at `AfterOpaque` or `AfterTransparent` into the view's
  linear HDR color and writable reverse-Z depth. GTAO uses the stock prepass before `AfterOpaque`.
- `PostProcessPass` (with defaulted `collect_diagnostics`) runs in registration order around tone
  mapping; each node reads prior color and writes a pooled target. `nara_post_process` owns shared
  FXAA, 3D LUT grading, mask outlines, and custom fullscreen materials (`PostProcessPlugin` ahead of
  3D passes); `nara_render_core` keeps `SceneComposite`/bloom. Scene images inherit the chain
  (`PostProcessMode::Disabled` opts out); `nara_post_process_3d` owns TAA, SSR, motion blur, and DoF.
- `debug-draw` registers 2D and 3D line overlays with the view and fixed-canvas mapping.
  `gpu-timestamps` reports asynchronous timings on devices with native timestamp queries.
- **GPU Debug Annotations**. Label GPU objects and encoders `nara_<domain>_<subject>` and preserve
  telemetry labels. Use static `<domain>.<pass>[.<substage>]` markers and RAII groups from
  `nara_render_core::gpu` on every backend. Only timing queries depend on timestamp support.

### 2D and 3D passes

- 2D renders sprites, animation, tilemaps, lighting, and particles. Lighting composites a
  premultiplied sprite and tile layer before HDR, reuses per-view bindings, and considers blockers
  intersecting each light's circle. World tile buffers follow tile and transform revisions.
  `DirtyTileChunk` rebuilds only affected chunks. Projection uses immediate data when supported
  and a view uniform otherwise. `WorldCanvas` keeps nearest sampling and letterboxing with effects.
- 3D uses metallic-roughness PBR. Camera IBL bakes diffuse irradiance coefficients and prefiltered
  GGX reflections with a shared BRDF lookup buffer and analytic fallback. Stabilized directional
  cascades and a reverse-Z local shadow tile atlas cover directional, point, and spot lights.
  The graph owns IBL scratch. The 3D renderer owns cached environment products.
- The opaque and masked reverse-Z prepass feeds shading, ordered translucency, and overlays.
  Compatible unskinned opaque and masked instances batch within a camera's visibility set.
  A 3D camera can use four coverage samples and resolve scene color and reverse-Z overlay depth.
- Clustered Forward assigns local lights and reflection probes in logarithmic depth slices in one
  storage binding. Probes use local box projection and blend into the camera environment. Higher
  priority wins, followed by smaller probes. Camera environments reserve shared prefiltered cube
  array capacity before local probes. GTAO uses resolved depth to attenuate indirect light.
- `Fog3d` integrates distance and height along the camera ray in linear radiance after the material
  color hook. It reuses the view buffer and coverage path. Particles, billboards, ribbons, and
  decals use the 3D effects passes. Decals use receiving depth normals and match color and depth
  coverage with soft particles under 4× MSAA. Transparent meshes and effects share depth ordering.
- PBR samples all ten material slots and uses the same base-color UVs for shading, depth, and
  shadow coverage. Clearcoat adds a GGX lobe with its own normal and roughness. Sheen uses Charlie
  Smith visibility and directional albedo to attenuate the base layer under direct, ambient, and
  environment light. The fragment layout uses 14 sampled textures and seven storage buffers.
- Dense and sparse morphs share an indexed stream per mesh in the frame ring. Each draw selects
  its own weights. Color, depth, and shadow shaders apply deltas before skinning. CPU view and
  shadow culling use conservative deformed bounds.

### Shader Modules

- Shader owners lower their own `shaders/` roots via `nara_shader_build` (WESL `=0.6.0` and
  Naga `=30.0.2`). Cargo `links` metadata publishes shared `core::*`/`post::*` from zero-dep
  `nara_render_shaders` (direct normal dep) and `pbr::*` from `nara_pbr_shader`. The latter owns the
  GPU-free PBR material contract and pipeline manifests and is excluded from pure 2D builds. `nara_cook` emits validated plain WGSL.
  `shader-wesl` opts into virtual runtime compilation for development or code-first shaders.
- Public modules include `nara::core::math`, `nara::core::color`, `nara::pbr::brdf`, and
  `nara::post::fullscreen`. Entry shaders declare explicit roles (`.2d.wesl`/`.2d.wgsl`,
  `.3d.wesl`/`.3d.wgsl`, `.post.wesl`/`.post.wgsl`, `.ui.wesl`/`.ui.wgsl`), while bare `.wesl` and
  `.wgsl` files serve as `nara.shader-lib` shared library modules imported via `package::` (with
  ambiguity checks when both extensions share a stem). Imports are module-local and cannot be
  re-exported. Lower imports and feature flags before material validation and report diagnostics
  with the resolved source file and declaration line.
- `Material2dGeneration::from_shader_source` / `from_wesl` and `ShaderMaterial3d` accept plain WGSL and
  lowered WESL through their shader contracts. Module-wide directives belong to the complete
  shader. 2D opaque hooks preserve fragment coverage. A `ShaderMaterial3d` hook extends stock PBR color
  with optional typed `MaterialParameters`, with Naga checking Group 3 uniform layout and opaque
  coverage while stock vertex, depth, and shadow rules apply. Wave 3 adds `.3d.wesl` delivery
  (`Shader3d`, tag 22) and three-tier WebGPU layouts (`FullPbr`, `LeanPbr`, `UnlitCustom`)
  within the `16` textures / `16` samplers / `8` fragment storage buffers / `4` bind groups budget.
- `.post.wesl` and `.post.wgsl` produce `PostProcessShaderAsset` entries with source texture and
  sampler in group 0 and an optional typed uniform at binding 2. `CustomPostProcess` keeps the last
  validated effect active while validating a replacement shader or parameter layout.

### Color

Render and composite in linear light. `HdrSettings` selects tone mapping, while `BloomSettings::mode`
selects `MipChain` or `Classic` bloom. Targets with 3D views default to AgX tone mapping when
`HdrSettings` is absent (`HdrSettings::linear()` opts out). Tone-map linear `Rgba16Float`
intermediates for sRGB presentation and capture. `ColorGrading::new` interpolates sRGB cube coordinates
and texels as encoded values before decoding the result to linear light. Use `LutDomain::Linear` for
linear-authored cubes. See [capture verification](ADR-008-agent-tooling-and-verification-contract.md).

## Consequences & Trade-offs

- Declared targets, resource lifetimes, and extension hooks let mixed 2D and 3D frames reuse work.
- Custom passes must declare hazards and match attachment formats and sample counts. Pooled outputs
  remain live until consumers release their leases.

## Considered Options

- **Shared device and compiled graph**. Accepted for validated hazards and reusable transient storage.
- **Unchecked manual pass ordering**. Rejected because it cannot validate attachment versions or aliasing.
- **Runtime WESL in default shipping profiles**. Rejected because validated WGSL covers cooked loading.
- **Editor shell in core renderer crates**. Rejected because the WGPU seam supports both native hosts
  and standalone games with independent dependency graphs.
