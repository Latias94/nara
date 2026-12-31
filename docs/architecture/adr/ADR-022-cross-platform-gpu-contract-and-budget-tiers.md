# ADR-022: Cross-platform GPU contracts and render budgets

- **Status** Accepted
- **Date** 2026-12-30

## Context & Decision Drivers

Night Relay, Relay Vault and the editor share a renderer across native and browser devices.
A single PlatformTier couples shader layout support to memory policy. Some Mali and Adreno
Vulkan adapters expose three storage buffers per stage, fewer storage textures and fewer
color attachments. A core-sized request fails before a simpler 2D pipeline can run. Android
swapchains may also lack mutable view formats.

An iPhone 16 Pro can support an advanced shader layout while benefiting from a compact tile
budget. A Steam Deck shares memory with the CPU. A browser on an RTX 4090 exposes a browser
contract even when the game can afford a larger working set. Hosts need independent choices.
Scaling idle retention by 128 bytes per pixel raised a 64 MiB limit to about 386 MiB at
2622 × 1206 and 1,012.5 MiB at 4K. Active attachments need separate admission.

## Decision Outcome

### Two independent axes

`RuntimeRenderProfile` pairs a `GpuShaderContract` with a `RenderBudgetPreset` in
`nara_render_settings`. PlatformTier remains a source of initial defaults for existing callers.

| Shader contract | Admission |
| --- | --- |
| Restricted | Use measured limits and downlevel stage flags for every requested layout. |
| PortableWebGpu | WebGPU Core includes four groups, eight storage buffers, four storage textures, 16 sampled textures, 16 samplers and 12 uniform buffers per stage where applicable. |
| Native | Promote tested ceilings within the adapter limits. Keep DX12 non-sampler bindings at or below 65,536 and guard Lavapipe indirect count draws. |

Fret Portable and Native correspond directly to PortableWebGpu and Native. Restricted needs
an individual layout check. Compact, Balanced and Desktop map directly to the three rows below.
All sizes are MiB. The total is a profiling target with shared headroom. Individual ceilings
bound their own domains. The UI column reserves one aggregate limit across all UiId surfaces.

| Budget | Total target | Idle | Active graph | UI atlas | Quality |
| --- | ---: | ---: | ---: | ---: | --- |
| CompactTbdr | 256 | 96 | 96 | 8 | Low |
| BalancedUma | 768 | 288 | 288 | 24 | Medium |
| Desktop | 2048 | 512 | 768 | 64 | High |

Idle retention ceilings cover the steady-state frame working set (capping idle history at 25%
and giving unused history headroom to transient targets) so admitted frames do not thrash
`create_texture` every tick; unused textures still expire via `IDLE_EVICTION_FRAMES` and shrink
under elevated or critical memory pressure. The explicit `RenderMemoryBudget::desktop()`
constructor retains the historical 512 MiB target and surface scaling for 4K MSAA reuse, capped
at 1 GiB. The default, PlatformTier and host preset paths use the table. A caller-supplied idle
limit always bounds the scaled target.

### Four layers of host customization

1. **Hardware truth.** An externally supplied wgpu device sets the available limits and enabled
   features. For an owned device, intersect adaptive ceilings with adapter limits, including
   alignment, compute and attachment constraints. Strict portable requests report missing
   limits and stage flags. Required features succeed or return an error. Optional features
   pass through adapter and submission policy. Generic optional features exclude experimental
   bits. Ray queries need explicit opt-in. Report the effective contract after opening.
2. **Preset factories.** The host considers mobile OS, browser deployment, device type and
   the tile memory hint. A game can resolve any pairing into a mutable `ResolvedRenderConfig`.
   Quality supplies defaults for effects selected by the game.
3. **Game policy.** Install one optional `RenderConfigCustomizer` resource. On device installation
   it receives immutable `AdapterFacts` and mutable defaults. Explicit world budgets and quality
   take precedence. On recovery, refresh each host default only while its ECS change tick
   matches the installation tick. This preserves even an explicit write of the same value.
   Live player graphics settings and per-viewport or per-camera overrides
   select quality within the available device and shared memory limits.
4. **Runtime pressure and admission.** Account for physical graph slots before acquisition,
   including mips, layers and samples. Reuse compatible slots across sequential destinations.
   The per-submission `max_active_texture_bytes` limit includes exclusive uploads, internal
   image outputs, new producer leases and both halves of new or resized history and field pairs.
   Reused resident pairs and producer slots incur no new charge. Optional histories may skip
   as a group. Check late history requests before acquiring their pairs.
   Only Metal with `transient_saves_memory` guarantees zero backing for `TRANSIENT_ATTACHMENT`.
   Charge full estimated bytes on Vulkan even with that hint, since an image may require
   ordinary memory. Apply the same rule to idle retention. A byte-budget error reports
   requested and allowed bytes before allocation. Idle transient and history pools share
   the smaller of the world ceiling and any explicit renderer cap, including zero.

### Static and live configuration

Choose required limits, feature bits and strictness before device creation. Changing these
requires a new device epoch. Re-evaluate adapter defaults on recovery. At frame boundaries,
change residency, quality, resolution and effect choices using live resources. A pressure
response may retry a smaller graph after admission fails. Existing GPU leases retire normally.

`nara_render_frame` owns GPU-free `PipelineRequirements` and stage counts for Cook, CI and
runtime. Check each visible stage across groups, attachment count and bytes per sample,
storage access and compute support. Strict Core requires fragment writes. Vertex writes need
`VERTEX_WRITABLE_STORAGE`. Count dynamic bindings once per layout. Check vertex buffers, their
sum with groups and the maximum binding index. Use enabled format features and device-effective
attachment usages for four samples. Color also requires resolve. Depth only needs sample support.

### Presentation and delivery

Prefer a native sRGB surface. For plain UNORM with SURFACE_VIEW_FORMATS, use the compatible
sRGB view. On immutable UNORM, composite the window, canvas and overlays into a pooled target,
then encode linear RGB to sRGB in the final pass and preserve alpha. Image outputs retain
their declared color space. The extra pass participates in graph admission and lazily creates
one group with one non-filtering texture binding, independent of the post-processing layouts.

Cook selects a single NIMG variant per target package, using BC5/BC7 on qualified desktops,
ASTC on supported mobile devices or ETC2 where appropriate. Select a compatible package
before upload and budget any decoded fallback. Retain the existing NIMG identity.

### Delivery and verification

| Phase | Scope |
| --- | --- |
| 0 | Device negotiation, typed host policy, CPU layout checks, fixed idle caps, graph admission and three surface paths. |
| 1 | Android/iOS Winit hosts, per-pipeline 3D, World3D and VFX checks, compact MSAA and SSR policy, memoryless selection and probe depth, aggregate UI enforcement and mobile compression selection. |
| 2 | Qualify a three-storage-buffer 3D ABI if market evidence warrants the layout cost. |
| 3 | Qualify desktop layouts with five or more groups and authored F16 shaders. |

CPU CI exercises these per-stage and render-target limits in the render core WGPU tests.

| Adapter | Storage buffers | Storage textures | Sampled textures | Color attachments |
| --- | ---: | ---: | ---: | ---: |
| Restricted-1 | 1 | 1 | 8 | 1 |
| Restricted-2 | 2 | 1 | 16 | 2 |
| Mali-like-3 | 3 | 2 | 16 | 3 |
| Mobile-4 | 4 | 2 | 16 | 4 |
| Native-6 | 6 | 2 | 16 | 4 |
| Native-7 | 7 | 2 | 16 | 4 |
| Portable-Core | 8 | 4 | 16 | 8 |
| Native-High | 16 | 8 | 32 | 8 |

Exercise 0/3/4-buffer 2D and 7/8-buffer 3D layouts, missing stage flags, dimensions from
2048 through 16384 and resolve support. Native pixel readback verifies the immutable path.

## Consequences & Trade-offs

- Earlier diagnostics allow a host to choose a smaller layout or graph deterministically.
- Immutable surfaces cost an intermediate and a fullscreen draw. Smaller idle pools may
  increase allocation churn. Preset targets require hardware profiling on each deployment.

## Considered Options

- **Independent contracts and budgets** preserve mixed hardware and deployment choices.
- **One platform ladder** couples shader legality to a memory estimate and loses valid combinations.
- **A string settings registry** adds parsing and ordering rules to a typed initialization path.
