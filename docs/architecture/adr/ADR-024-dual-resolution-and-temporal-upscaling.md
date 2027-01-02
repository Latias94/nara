# ADR-024: Dual resolution and temporal upscaling

- **Status** Accepted
- **Date** 2027-01-02
- **Extends** [ADR-003](ADR-003-shared-gpu-rendering-and-color.md) and [ADR-022](ADR-022-cross-platform-gpu-contract-and-budget-tiers.md)

## Context and decision drivers

Tideport and Render Foundry need adaptive 3D shading alongside split screens, render-to-texture
views and display-resolution UI. Changing a virtual canvas or replacing an image changes target
identity and pointer mapping. Pending GPU work can overwrite the last usable history when a
later submission fails. The portable path must fit WebGPU Core and support independent views.

## Decision outcome

### One admitted plan per view

- Keep the physical viewport, picking and screen UI in display space (D). Preserve authored
  WorldCanvas and PixelArt semantics. Classify primary windows, main images, auxiliary targets
  and manual canvases explicitly. Each image has a local active rectangle and allocation.
- Render space (R) uses the admitted maximum allocation throughout scale changes. Quantize each
  positive axis below native scale as `min(d, max(ceil(d/4), 1, round(d*s) & ~1))` for both
  active size and capacity. Native preserves odd dimensions. Skip zero-size targets.
- The existing DRS controller drives dynamic requests. The camera's TemporalUpscaler selects
  a policy, backend and admission preference. TaaSettings supplies quality defaults or overrides.
  Both share one reconstruction. Standalone explicit jitter retains its period.
  Validate scale at extraction and capture UpscalerRequest by view in each packet's
  OverrideSnapshot. Reject invalid policies with the view ID. Standalone quantization
  preserves the display axis for invalid input. Round valid binary scales and phases exactly.
- Inspect requests and capabilities, resolve image dependencies, compile every target graph,
  budget physical slots and history, then freeze ResolvedViewPlan before acquisition and encoding.
  Strict rejects the first unmet constraint. PreferTemporal records requested and resolved
  quality, reason and bytes. Replan the batch whenever a fallback changes requirements.
  Track submission charges and peak residency separately, including private adapter memory.
- The renderer produces depth, motion, lighting, transparency, world UI, reactive coverage and
  exposure in R. Reconstruct is the sole automatic R to D transition. Run sharpening, camera
  effects, bloom, tone mapping, merge, screen UI and output transfer in D. Custom passes declare
  their domain. Use the same grid for unmigrated paths. Identity can elide a compatible draw.
- The interface freeze leaves native TAA, PBR and shader selection unchanged. The new bias
  applies only when the new temporal kernel runs. RenderInput carries admission results
  by view ID. ViewGraph, scoped effects and RenderPassContext read that same plan.
  With no admission override, they see the camera viewport on its native grid.

### Sampling and reconstruction

Use actual active widths for `s = R.width / D.width`. The phase is the accepted ordinal modulo
`round(8 / s²)`, giving 8, 14, 32 and 128 phases at 100%, 75%, 50% and 25%. Use Halton(2,3)
starting at one, subtract half a pixel, and apply `log2(s) - 1` mip bias. Map local stable UV to
`(origin + uv * size + jitter) / allocation`. Reproject with stable velocity once, then apply
previous jitter and region. Reject invalid history before clamping each tap to active texel
centers or integer bounds. Dispatch with ceiling division and guard inactive lanes.

RegionUniform and ImageRegionUniform use two 16-byte unsigned vectors. The first holds x, y,
width and height. The second holds allocation width, height and two zeros. Shared WESL helpers
lower at build time. Integer geometry spans u32. RegionUniform conversion checks bounds
and limits each allocation axis to 2^23 for exact half-texel centers. Device limits still apply.
Both built-in tiers require all six inputs.

| Input | Contract |
| --- | --- |
| Color | Linear premultiplied Rgba16Float HDR |
| Depth | Reverse-Z and previous D depth, with nearest-depth motion dilation |
| Motion | Rgba16Float xy stable current minus previous viewport UV, Y down, z predicted previous log2 view depth, w invalid 0, geometry 1 or sky 2 |
| Reactive mask | R8Unorm, clear once per view, versioned Load and Max or equivalent reduction, explicit zero when empty |
| Exposure | Explicit scene and history pre-exposure conversion |
| Sampling | Current and previous jitter, active regions and actual mip bias |

ViewGraph publishes a reactive version when its pass declares the reserved output. A later
writer reads the previous version. World overlays opt into the final attachment and the graph
inserts a zero clear if no writer participated. The registered ReconstructionPass declares
attachment formats and usage. Core schedules it after overlays and lends region-bound views
and the encoder. TemporalExposure separates scene and previous pre-exposure from the optional
GPU display exposure. External mode allocates no built-in candidate or previous history.

Depth, motion and normal share one winning sample. Never replay simulation for reactive writes.
Tier 0 group 0 binds uniform, filtering sampler, HDR, depth, motion, mask, exposure, previous
HDR and previous depth at 0 through 8. Use depth sampling for reverse-Z and unfilterable loads
for exposure and previous depth. Store HDR and R16Float reverse-Z depth in two outputs (10 bytes per sample).
Tier 1 adds RGBA8Unorm statistics at binding 9. Encode the log-luminance mean divided by
16, standard deviation divided by 8, confidence and lock. The three outputs occupy 14 bytes per
pixel. The WebGPU attachment cost is 18 bytes per sample for device admission.

### Transactional history

Key each slot by GPU epoch, source generation, canonical target, registration generation and
RenderViewId. Reject duplicate identities. Exclude scale, active R, phase, frame and order.
Reserve K+1 versions per chain including the protected committed version. Compact and Balanced
use K=1. Desktop admits K=2 when affordable. Apply backpressure only to saturated chains.

Reserve, record and submit a candidate. Commit only after GPU completion, valid publication,
successful parents and a window presentation receipt where applicable. Abort descendants on
failure. Retain leases through physical retirement. Settle CPU poses, sampling ordinal, GPU
history, exposure, external attempts, published values and DRS feedback together.
HistoryTransactions tracks a same-view speculative parent separately from cross-target
publication dependencies. Its owner supplies the pass registry as a HistoryHook to fan out
commit, abort and physical retire by transaction ID. Producer candidates retain aborted leases
until retire. Epoch mismatches and duplicate callbacks never settle a new candidate.

Camera cuts, projection jumps, D changes and epoch changes reset all domains. Lighting cuts
also reset reconstruction. Backend switches reset reconstruction alone. Scale, phase, ordinary
motion and pure origin rebases preserve history. Skipped or failed work never advances it.

### Fusion and native adapters

Fuse contiguous pixel-local invocations in execution order. Preserve scope, load, alpha,
precision, both LUT snapshots and their interpolation domains. Apply dither once at terminal
quantization and preserve final sRGB transfer. RCAS, FXAA, depth of field, motion blur, bloom
mips, AfterBloom hooks, custom materials, UI, external SDKs and scope or load changes split runs.
CompositeBloom captures the region, sampling mode and sanitized intensity. Merge before an
AfterBloom hook and omit that contribution from the following tonemap.
With zero sharpening a stored candidate may be read directly if it stays exclusive, needs no
seed or conversion and cannot be overwritten downstream.

The native-only non-Send NativeReconstructionDispatcher exposes typed adapters and a device
reset hook. Cache discard and device retirement notify it with the affected GPU epoch. Probe, admit and prepare
before acquisition. Borrow graph views and the encoder for encode. The engine alone submits.
A borrowed view can be cloned, so adapters must honor the lifetime contract. Settle each attempt,
retire views and reset on device changes. Serialize adapters without rollback and discard their
private history on failure. Replan unsupported requests before encoding. Discard a failed encoder
and all candidates before retrying. Keep vendor SDKs, HAL access and FFI outside the engine.

## Consequences and alternatives

A fixed allocation costs more than resizing on every change and avoids churn. Speculative
versions cost memory and preserve rollback that an unprotected ping-pong pair cannot provide.
The core owns scheduling without reverse renderer dependencies. Producers and consumers share
one region ABI. Native adapters require separate qualification. Wasm compiles only built-in paths.
