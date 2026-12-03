# ADR-003 Shared GPU, rendering, and color

**Accepted on 2026-11-24**

`nara_render_core` owns the WGPU device and texture contracts, frame extraction, native
presentation, GPU resource caches, and render graph. `nara_render_2d` owns camera extraction, sprites,
sprite animation, materials, and tilemaps. `nara_render_3d` owns 3D camera extraction, mesh drawing,
materials, lights, and shadows. The renderers share `encase` parameter encoding and Naga contract
validation in `nara_render_core`. `nara_ui` owns game HUD encoding under its `wgpu` feature.

## Device and frames

- The editor startup requests the union of renderer features and limits. `SharedWgpuContext`
  carries the shared `wgpu::Device` and `Queue` and one `Arc<DeviceErrorState>`. Install the device
  loss and uncaptured error callbacks once when creating the device. Both renderers observe that
  error state. Nara accepts the application device and observes its callbacks through a WGPU-only
  interface, so the standalone game runtime keeps its own device lifecycle and dependency graph.
- An acquired `SurfaceFrame` borrows the surface. Present or discard the frame before
  reconfiguring or releasing the surface.
- Reuse owned image outputs, scene attachments, and pass scratch textures through one
  `TextureCache` per renderer. The configurable idle budget estimates format block bytes,
  mip levels and sample counts. Hold leases through queue completion and external sampling.
  Reuse transient frame buffers with `FrameRingBuffer`. Its cache budget counts both staging and
  destination buffers, including pairs waiting on GPU work. The 3D pass retains a dense,
  world-scoped instance table and a device-local draw buffer. It uploads coalesced dirty ranges
  once per submission. Destinations share that buffer and prepare their own visibility lists,
  outline masks, and frame-image bindings. Geometry bind groups reuse frame-ring buffers while
  their binding ranges remain stable. A submission without 3D views releases instance residency.
  Rebuild `DirtyTileChunk` GPU data only for affected chunks. Keep synchronous pipeline validation
  out of frame submission and return device failures through the normal surface lifecycle.
- `RenderGraph` builds one `CompiledRenderGraph` per physical destination. Each in-place update
  writes a new logical version of the same attachment and waits for readers of its previous
  version. Separate attachments with identical descriptors share a slot only when their
  lifetimes do not overlap. Scratch textures with `COPY_DST` stay exclusive within a
  submission because queue uploads run before the encoded passes. `RenderFrameBuilder`
  groups views by destination and orders image
  producers before consumers. All destinations record into one encoder and sample declared
  frame images in the same submission. The game can render to both its window and image targets.
- GPU preparation consumes resolved and decoded product snapshots. Mesh and material identities
  belong to the asset store, and external model parser types stay in the source importer.
- Window and offscreen targets use the same host. The 2D and 3D plugins declare the nodes and
  attachments of each `RenderViewPass`. Cameras execute in packet order, including each view's
  overlays. Lighting and bloom record as graph nodes, and the composite applies tone mapping
  before screen overlays. An explicit virtual-resolution `WorldCanvas` retains its nearest
  sampling and letterboxing when effects are enabled.
- Targets with 3D views default to ACES and multiscale bloom when bloom is enabled. `HdrSettings`
  selects the tone mapper and bloom filter for either dimension. A `Material3d` shader extends
  stock PBR color with optional typed `MaterialParameters` and retains the mesh pipeline's coverage,
  depth, and shadow rules. A 3D camera can request four coverage samples. It resolves color into
  the shared scene raster and resolves reverse-Z depth for the view overlays that use it.
- Camera environments bake diffuse irradiance coefficients and prefiltered GGX reflections on the
  device, with a shared BRDF lookup buffer and an analytic procedural fallback. Directional lights use
  stabilized cascades. Shadowed point and spot lights share one reverse-Z tile atlas. Compatible
  unskinned opaque and masked instances share draws within each camera's visibility set.
  An opaque and masked reverse-Z prepass supplies depth to shading, ordered translucency,
  and overlays. IBL bake scratch belongs to the graph, while cached environment products
  belong to the 3D renderer.
- A 3D camera can apply distance and height fog to scene surfaces in linear radiance. The PBR
  fragment stage integrates the height profile along the camera ray and applies fog after the
  material color hook. Fog uses the existing view buffer and shares the color and coverage paths.
- The PBR renderer samples all ten cooked material slots. The shaders use the same base-color UV
  mapping in shading, depth prepass, and shadow coverage. Clearcoat adds a GGX lobe with its own
  normal and roughness. Sheen uses Charlie Smith visibility and directional albedo to attenuate
  the base layer under direct, ambient, and environment lighting. The PBR fragment layout uses
  14 sampled textures and seven storage buffers.
- Dense and sparse morph targets share one indexed stream per mesh in the frame ring. Each draw
  selects its own weights. Vertex shaders apply the deltas before skinning in color, depth, and
  shadow passes. The CPU uses conservative deformed bounds for view and shadow culling.
- The 3D view clusters local lights and reflection probes along logarithmic depth slices in one
  storage binding. Probe boxes project the reflection ray in local space and blend into the
  camera environment. Higher-priority probes take precedence, followed by smaller probes.
  Camera environments and probes share a GPU-prefiltered cube array. Each target reserves capacity
  for its camera environments before selecting local probes. The camera can enable GTAO over the
  resolved reverse-Z prepass to attenuate indirect light. Decals use the receiving depth normal to
  avoid projecting onto perpendicular surfaces. Decals and transparent effects use camera fog,
  and decals and soft particles sample matching color and depth samples under 4× MSAA.
  Transparent meshes and effects share view-depth ordering.
- 2D lighting composites a premultiplied sprite and tile layer into each 2D view before HDR.
  It reuses per-view uniform buffers and bindings, and considers only blockers intersecting each
  light's circle. World-space tile buffers follow tile and transform revisions. Native 2D view
  projection uses immediate data when supported and a view uniform on other devices.
- HUDs and editor gizmos register overlays that load and update final color after compositing.
  View overlays run before compositing and can load the 3D view's read-only reverse-Z depth
  attachment on the same command encoder.
  A desktop plugin can install an overlay in the world registry during configuration. The desktop
  presenter also admits window-space overlays without cameras. `RenderPresentationHook` publishes
  input geometry after the matching swapchain presentation. During surface recovery it invalidates
  geometry while preserving input ownership until the next presentation or detachment.
- Registered `PostProcessPass` nodes run in registration order on either side of tone mapping.
  A node reads the preceding world raster and writes to a separate pooled attachment. `ScreenFade2d`
  applies at final output and screen overlays follow it. Stock FXAA, 3D LUT grading, vignette, and
  mask-based outlines use the same registration API as authored effects. Scene image targets inherit
  this chain. Auxiliary images can use `PostProcessMode::Disabled` to keep their authored channels.
- The `debug-draw` feature registers a game-side 2D and 3D line overlay. Its clip space follows
  each extracted view and the fixed-canvas display mapping. The `gpu-timestamps` feature reads
  submission timing asynchronously when the device supports native timestamp queries.
- Submit Nara's work before GPUI's sampling pass on the same queue. Pass `WgpuImageOutput` through
  `WgpuAtlas::import_image` as `owner: Arc<_>`. The producer and the sampler keep the image alive
  through their respective `on_submitted_work_done` callbacks. When all pooled targets are in use,
  the viewport keeps its current image and retries when it can render another frame.
- Reuse the imported image while the viewport is unchanged. When only the image changes, replay
  retained UI geometry with the updated texture view. Schedule real-time viewports independently
  of otherwise idle editor chrome. The viewport worker submits immutable sprite and overlay
  packets on the shared queue. Keep picking and camera state tied to the image registration,
  window geometry, and successful presentation that made that state visible.

## Shader modules

- Author stock shaders under `crates/nara_render_core/shaders`. The build lowers each root and
  permutation with WESL 0.6 and validates the emitted WGSL with Naga 30.0.2. Render passes use the
  generated text. Both uniform and immediate tile projections and both stock and custom material
  bases are checked at build time.
- `shader-wesl` enables virtual compilation of game shaders. The public helpers are
  `nara::core::math`, `nara::core::color`, `nara::pbr::brdf`, and `nara::post::fullscreen`.
  Use `package::` for modules in the project asset root. Project imports are local to each module
  and cannot be re-exported.
  WESL lowers imports and feature flags before material validation. Diagnostics identify
  the source file and declaration line.
- Code-first materials accept plain WGSL and lowered WESL through the same 2D and 3D contracts.
  Module-wide directives belong to the complete shader. Opaque 2D materials preserve coverage.
  The assembled 3D color hook retains the stock stages and coverage. Naga checks that its Group 3
  uniform matches the declared layout and that its call graph preserves opaque coverage.
- `.post.wesl` lowers to WGSL for `PostProcessShaderAsset`. The fragment entry reads the source
  texture and sampler in group 0. It may declare a typed parameter uniform at binding 2.
  `CustomPostProcess` consumes the resulting asset in either stage and keeps the last validated
  effect active while checking a replacement shader or parameter layout.

## Color

Nara renders in linear space and exports `Rgba8UnormSrgb` viewport textures with
`RENDER_ATTACHMENT | TEXTURE_BINDING` usage. HDR can use a linear `Rgba16Float` intermediate and
tone-map into the same import format.

`ColorGrading::new` treats cube coordinates and texels as sRGB. The pass interpolates the encoded
texels, then decodes the result to linear light. Use `LutDomain::Linear` for linear-authored cubes.

The atlas import declares sRGB transfer and premultiplied alpha for translucent content. An opaque
viewport may use straight alpha with alpha of one. Editor chrome composites in
`WgpuSceneColorSpace::SrgbEncoded`, matching the Design Kit's colors, one-pixel borders, and glyphs.
Qualify the import and present conversions together to avoid a second gamma conversion.
