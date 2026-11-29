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
- Reuse owned image outputs, scene attachments, and pass scratch textures through one
  `TextureCache` per renderer. The configurable idle budget estimates format block bytes,
  mip levels and sample counts. Hold leases through queue completion and external sampling.
  Reuse frame buffers with `FrameRingBuffer`.
  Rebuild `DirtyTileChunk` GPU data only for affected chunks. Keep synchronous pipeline validation
  out of frame submission and return device failures through the normal surface lifecycle.
- `RenderGraph` orders pass dependencies and allocates compatible transients across disjoint
  lifetimes. `RenderFrameBuilder` groups immutable views by physical destination and orders image
  producers before consumers. Passes sample declared frame images within the same GPU submission.
  The desktop runner admits the game's `RenderImageTargets` alongside the window. Cameras with
  orthographic 2D and reverse-Z 3D projections share the view packet and execute in camera order.
- GPU preparation consumes resolved and decoded product snapshots. Mesh and material identities
  belong to the asset store, and external model parser types stay in the source importer.
- Window and offscreen targets use the same host. The 2D and 3D plugins each register a
  `RenderViewPass` for their dimension. Each registered pass completes the lifetime of
  its scratch attachments before yielding to the next pass. The shared HDR composite applies tone
  mapping and optional bloom before overlays. An explicit virtual-resolution `WorldCanvas` retains
  its nearest-sampled composite and letterbox when effects are enabled.
- Targets with 3D views default to ACES and multiscale bloom when bloom is enabled. `HdrSettings`
  selects the tone mapper and bloom filter for either dimension. A `Material3d` shader extends
  stock PBR color with optional typed `MaterialParameters` and retains the mesh pipeline's coverage,
  depth, and shadow rules. A 3D camera can request four coverage samples. It resolves color into
  the shared scene raster and resolves reverse-Z depth for the view overlays that use it.
- Camera environments bake diffuse irradiance and prefiltered GGX reflections on the device, with
  a shared BRDF lookup texture and an analytic procedural fallback. Directional lights use
  stabilized cascades. Shadowed point and spot lights share one reverse-Z tile atlas. Compatible
  unskinned opaque and masked instances share draws within each camera's visibility set.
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
- The `debug-draw` feature registers a game-side 2D and 3D line overlay. Its clip space follows
  each extracted view and the fixed-canvas display mapping. The `gpu-timestamps` feature reads
  submission timing asynchronously when the device supports native timestamp queries.
- Submit Nara's work before GPUI's sampling pass on the same queue. Pass `WgpuImageOutput` through
  `WgpuAtlas::import_image` as `owner: Arc<_>`. The producer and the sampler keep the image alive
  through their respective `on_submitted_work_done` callbacks. When all pooled targets are in use,
  the viewport keeps its current image and retries when it can render another frame.
- Reuse the imported image while the viewport is unchanged. When only the image changes, replay
  retained UI geometry with the updated texture view. Schedule real-time viewports independently
  of otherwise idle editor chrome.

## Color

Nara renders in linear space and exports `Rgba8UnormSrgb` viewport textures with
`RENDER_ATTACHMENT | TEXTURE_BINDING` usage. HDR can use a linear `Rgba16Float` intermediate and
tone-map into the same import format.

The atlas import declares sRGB transfer and premultiplied alpha for translucent content. An opaque
viewport may use straight alpha with alpha of one. Editor chrome composites in
`WgpuSceneColorSpace::SrgbEncoded`, matching the Design Kit's colors, one-pixel borders, and glyphs.
Qualify the import and present conversions together to avoid a second gamma conversion.
