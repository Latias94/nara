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
- Devices follow `Starting -> Live -> Lost -> Retiring -> Starting / Closed`. Windows track
  `SurfaceDetached`, `ZeroExtent`, `Occluded`, `Ready` and `Closing`. Callbacks enqueue events and wake
  the owner, which serializes submission and destruction outside application locks. On loss, close
  the epoch immediately, fail pending tickets without waiting, retire via RAII and rebuild caches
  from CPU or refetched products. Hosts share a `wgpu::Device`, `wgpu::Queue` and callback hub
  under [the editor contract](ADR-007-unified-ui-and-editor-architecture.md).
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

- Compile one `CompiledRenderGraph` per destination. Validate all passes, then walk reads backward
  from side effects, declared outputs, and external writes. Cull unreachable `side_effect: false`
  passes. In-place writes wait for prior readers. Identical transients alias across disjoint
  lifetimes. Queue-writable `COPY_DST` scratch stays exclusive within a submission. WebGPU forbids
  queue writes to `Depth32Float`, so its encoder-ordered copies may alias across disjoint lifetimes.
- Per-version `AttachmentIntent` and liveness determine `write_is_discardable` for dead local
  writes without continuation. Only whitelisted, full-coverage, single-physical-pass `Clear + Discard`
  attachments use TBDR `TRANSIENT_ATTACHMENT` (Metal `MTLStorageMode::Memoryless`). Require
  `transient_saves_memory == Some(true)` for this path and its 0-byte `TextureCache` accounting.
- `RenderFrameBuilder` groups ordered 2D and 3D views by destination. One encoder records image
  producers before consumers, including `StandardMaterial::with_base_color_render_image` via
  `frame_image()`. View overlays read reverse-Z depth before compositing. Screen overlays load
  final color even on camera-free windows. `RenderPresentationHook` publishes matching hit geometry.
  Recovery invalidates geometry and retains input ownership until presentation or detachment.

### Composable Render Pipeline

- L1 material hooks extend stock shading through `.3d.wesl` and `.2d.wesl` under the shader contracts below.
- L2 `PostProcessPass` nodes read prior color and write pooled targets in registration order around
  tone mapping. Scene images inherit the chain unless `PostProcessMode::Disabled` applies.
  `nara_post_process` owns FXAA, LUT grading, outlines and custom fullscreen materials.
  `nara_post_process_3d` owns TAA, SSR, motion blur and DoF.
- L3 `RenderFeature3d` and `RenderEffects3d` declare lighting demand per view. Features draw into HDR
  color and writable reverse-Z depth at `AfterOpaque` or `AfterTransparent`. GTAO uses the stock
  prepass. `Gpu3dPass` publishes `3d.depth` and `3d.normal` only for declared shared transient consumers.
- L4 custom `RenderViewPass` implementations declare graph nodes and attachments and can use
  `ViewFrameContext3d::build` to construct the shared 3D view context.
- `debug-draw` registers 2D and 3D line overlays with the view and fixed-canvas mapping.
  `gpu-timestamps` reports asynchronous timings on devices with native timestamp queries.
- Preserve telemetry labels. Use `nara_<domain>_<subject>` GPU labels and static `<domain>.<pass>[.<substage>]`
  markers with `nara_render_core::gpu` RAII groups on every backend.

### 2D and 3D passes

- 2D renders sprites, animation, tilemaps, lighting, and particles. Lighting composites a
  premultiplied sprite and tile layer before HDR, reuses per-view bindings, and considers blockers
  intersecting each light's circle. World tile buffers follow tile and transform revisions.
  `DirtyTileChunk` rebuilds only affected chunks. Projection uses immediate data when supported
  and a view uniform otherwise. `WorldCanvas` keeps nearest sampling and letterboxing with effects.
- 3D uses metallic-roughness PBR. Camera IBL bakes diffuse irradiance coefficients and prefiltered
  GGX reflections with a shared BRDF lookup buffer and analytic fallback. Stabilized directional
  cascades and a reverse-Z local shadow tile atlas cover directional, point, and spot lights.
  The graph lends scratch to `nara_render_3d`. Its internal `IblRenderer` owns IBL and probe caches
  and stays in the crate at the workspace DAG depth limits of 7/17.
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
- `Material2dGeneration::from_shader_source` / `from_wesl` and `ShaderMaterial3d` accept WGSL and
  lowered WESL. Directives apply to the whole shader. Opaque hooks preserve coverage. Naga checks
  3D coverage and Group 3 `MaterialParameters` for PBR color hooks. Stock vertex, depth and shadow
  rules apply. `Shader3d` (tag 22) supports `FullPbr`, `LeanPbr` and `UnlitCustom` within WebGPU's
  16 textures, 16 samplers, 8 fragment storage buffers and 4 bind groups.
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
