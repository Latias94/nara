# ADR-014: Clustered Lit PBR Decals, Next-Gen 3D VFX, Froxel Local Noise Fog, and Offline Graph Cook

- **Status**: Accepted
- **Date**: 2026-12-27

## Context & Decision Drivers

Modern 3D gameplay needs physically lit decals, bounded GPU particle ribbons, collisions, and
sub-emitters, spatially tiled volumetric noise fog, and pure-data shader/VFX authoring graphs
without breaching WebGPU Core binding ceilings (`[16T, 16S, 8B, 4I, 12U]` per stage), shipping
binary purity, workspace DAG depth (`req_depth <= 7`, `full_depth <= 17`), or zero-churn steady
rendering.

## Decision Outcome

### Clustered Lit PBR Decals and Surface Replay Parity (`nara_pbr_shader`, `nara_render_3d`, `nara_world_3d`)

- Clustered Lit PBR Decals reuse existing `G0:13` (`cluster_words`) and `G0:15` (`lightmap_array`)
  with zero additional texture, sampler, storage, or uniform bindings (`ΔT=0, ΔS=0, ΔB=0, ΔI=0`),
  packing 176 B (`44 u32`) decal records after lights/probes under a checked per-view/per-target
  byte budget reserving lighting first.
- `LightmapCache` collects the union of lightmap, cookie, and lit-decal texture requests across all
  targets, views, and probes before packing, preserving baseline lightmap/cookie admission shapes
  and strictly prioritizing baked lighting ahead of decals (`LightAtlasFallback::OmitDecalTexture`).
  Resident UVs normalize against physical resident texture dimensions rather than logical shrink
  targets, and `DecalPixels` decodes linear/sRGB/RG normal roles safely.
- `lit_material_surface` provides a uniform 5-argument entry across all material bases: Full/Lean
  PBR gate `apply_clustered_decals` under compile-time `@if(PBR_LIT)` (zero static `G0:13/15` refs
  in Depth/Shadow/Motion/Unlit), while `UnlitCustom` and `MToon` act as passthrough wrappers. All
  five lit/surface paths (`opaque_color`, `masked_color`, `opaque_mrt`, `normal_mesh`,
  `reflectance_mesh`) apply identical decal shading without altering `base_color.a` or alpha cutoff.
  Dynamic reflection probe cubemap captures omit clustered decals in v1 (`decal_view = [0; 4]`).
  `NotDecalReceiver` maps to `DrawData.flags` bit `1 << 6` across static and dynamic paths.
- `water.wesl` shares the pure-index probe offset helper in `cluster_grid.wesl` to check
  `reflection_view.y == 0u` and subtract `1u` identically to `reflections.wesl`.

### Next-Gen 3D VFX and `NVFX v1` Runtime (`nara_asset_formats`, `nara_vfx_3d`, `nara_render_3d`)

- Projected decals upgrade `DecalData` to a locked 128 B layout and bind `texture_2d_array<f32>`
  at `G0:5`, batching alternating textures into one draw and cluster table while preserving sort
  order and half-texel atlas clamping. `DecalMode3d::ClusteredLitPbr` extracts world-space
  `LitDecalSnapshot3d` items for per-view culling in `nara_render_3d`.
- CPU VFX adds dual-socket `BladeTrail3d` (`SpatialConsumerSet::Vfx`, zero `nara_animation` dep)
  with stable `EntityUuid` socket hydration, break/angle/rebase continuity, and mutually exclusive
  `ParticleClockPolicy3d::FixedDeterministic` checkpointing (`ParticleFixedState3d`).
- GPU particles occupy the trailing 8 B of the existing 112 B `Particle` stride for monotonic slot
  `generation` and `lineage_flags` (recursion depth + 4-bit rule index `<= 16`), use a 4-state
  `SimulationCommit` contract (`Noop`/`ResetOnly`/`Step`/`ResetAndStep`), snapshot analytical
  colliders/attractors (`MAX_PARTICLE_INTERACTORS = 128`) plus optional 3D `StaticSdfVolume3d`
  into unified `Contact` evaluation, dispatch double-buffered zero-readback `EventQueue[0..2]`
  sub-emitters (`OnCollision`/`OnDeath`), and run optional bounded `TrailPool` GPU ribbons verified
  by `(stream_generation, particle_slot, particle_generation)`.
- Lit CPU and GPU VFX bind the real post-`OpaqueComposite` `scene_lighting_group` (with real
  Froxel LUT, removing duplicate LUT bindings) even with zero transparent meshes, plus opt-in
  `ReactiveMask` output without re-simulating.
- GPU-free `NVFX v1` (`NpakEntryKind::VfxEffect3d = 35`) lives in `nara_asset_formats` so
  `nara_cook` never depends on `nara_vfx_3d`. `VfxEffect3dLoader` and `VfxEffect3dInstance` keep
  `nara_vfx_3d/runtime` free of `wgpu` and compilers with atomic hot-reload rollback.

### Froxel Local Noise Fog (`nara_world_3d`)

- `VolumetricFogFeature3d` builds coarse `8×8×4` tile candidate masks (`2 × u32` bitsets for up to
  64 local `FogVolume3d` media) honoring dual `ViewVisibility::sees` and reverse hi-then-lo highest
  set-bit traversal, proving bit-exact parity against full-scan evaluation across projections.
- The 64³ periodic `WorldVolumeNoise` texture splits cleanly from the 128² cloud weather map for
  shared fog/cloud consumption. Same-slice 3×3 temporal rejection preserves existing convergence
  while rejecting stale ghosting.

### Pure-Data Offline Graphs and Unified PSO Prewarm (`nara_pbr_shader`, `nara_cook`, `nara_render_core`, `nara_render_host`)

- Authoring graph IR moves behind `nara_pbr_shader/graph-authoring` (banned from shipping profiles
  and Wasm). Cook lowers `.shadergraph.ron` (`nara.shader-graph`) offline into `NM3S v1` (tag 22)
  and `.vfxgraph.ron` (`nara.vfx-graph`) into `NVFX v1` (tag 35) with recursive subgraph NIC1
  invalidation, node/port diagnostics, and explicit Cook rejection of uniform-driven vertex
  displacement (`nara.graph.displacement_history_unsupported`) so shipping Motion stays reflection-free.
- `Material3dDescriptor::custom_shader` (`NMAT v1` `FLAG_HAS_CUSTOM_SHADER = 1 << 2`) separates
  shader/custom-texture links from stock image links, proves compatibility at Cook time
  (`prove_material_3d`) with PSO manifest pairing, and hydrates with `ECS ShaderMaterial3d >
  Material3dDescriptor::custom_shader` precedence.
- `Gpu3dPass` unifies mesh and registered effect/feature PSO recipes (`PrewarmKey3d::{Mesh,Effect}`)
  under one terminating `StartupCritical`/`BackgroundLazy`/`DrawRequired` budget, caches MSAA
  depth-resolve source bind groups by resource generation, and folds effect/feature shader
  fingerprints into `NPLC v1` persistent cache keys.

## Consequences & Trade-offs

- Reusing `G0:13`/`G0:15` keeps stock PBR within `<= 14T / <= 7B` on WebGPU Core at the cost of
  sharing atlas capacity with lightmaps/cookies under strict priority ordering.
- Rejecting uniform-driven vertex displacement in `.shadergraph.ron` v1 keeps shipping Motion
  passes free of runtime reflection until previous-frame uniform snapshots are warranted.
- Keeping `.shadergraph.ron` and `.vfxgraph.ron` pure-data in v1 delivers full offline Cook, CLI,
  MCP, and runtime support immediately while deferring visual node canvases to future `fret-graph`.

## Considered Options

- **Dedicated decal texture bindings on PBR Group 0**. Rejected because WebGPU Core fragment stage
  limits (`16T`) leave no room without regressing custom PBR shader hooks.
- **Direct `nara_cook -> nara_vfx_3d` dependency for NVFX lowering**. Rejected because it violates
  ADR-001 crate layering and raises workspace full DAG depth above 17.
- **Runtime graph compilation in shipping profiles**. Rejected to preserve WebGPU cold-start speed,
  small Wasm bundles, and zero-compiler shipping purity.
