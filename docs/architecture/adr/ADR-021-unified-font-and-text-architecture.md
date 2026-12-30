# ADR-021: Unified font and text architecture

- **Status**: Accepted
- **Date**: 2026-12-30
- **Related decisions**: ADR-001, ADR-004, ADR-005, ADR-007, ADR-017

## Context & Decision Drivers

Night Relay uses localized callsigns alongside Latin UI. A chapter can introduce thousands of
new glyphs, while player input can introduce strings that the author never saw. UI documents
and world labels need consistent fallback, placement and rasterization. Browser startup must
fit a bounded working set even when the complete game contains several large collections.

A Unicode character map can identify missing scalars. It cannot predict contextual substitutions,
ligatures, bidirectional order or the glyph IDs produced after subsetting. These differences
make a scalar count alone an unreliable measure of a working text pipeline.

## Decision Outcome

### Ownership and identity

- `nara_asset_formats` owns portable values. Its optional `font` feature uses `skrifa` to
  validate every SFNT directory in a `FontContainer`. A container hashes its original bytes.
  A `FontFace` shares those bytes and retains the existing digest of bytes and little-endian
  face index. A `FontInstance` hashes the face ID followed by unique, tag-sorted axis tags
  and finite little-endian coordinates, with both signed zeros encoded as positive zero.
- The pure Rust `bmfont` module reads AngelCode text, XML and binary v3 into one bounded
  `BitmapFontMetrics` representation. It works with default features and leaves page resolution
  to the asset owner. Font delivery retains the existing Font product and wire identities.
- Upstream Fret owns shared tree-free shaping, GPU glyph residency, PixelCrisp rasterization
  and custom glyph shaders. Its shaping interface accepts text, language, script, direction,
  features, fallback order and instances. Layout consumers share cluster and placement data.
- Nara owns ECS and scene adapters. `nara_ui` bridges documents and assets. Future `Text2d`
  and `Text3d` adapters consume shaped runs and project them into their respective views.
  These integrations are opt-in. Stock `2d`, `3d` and `headless` profiles remain Fret-free.
- `nara_cook` owns corpus collection, offline subsetting, page production and delivery policy.
  Phase 1A implements identity, descriptor parsing, scalar diagnostics and delivery foundations.
  Shared shaping, subsetting, new raster paths and scene adapters are subsequent integration work.

### Hybrid static and dynamic residency

Cooked pages serve known runs. A bounded dynamic cache serves user input and uncovered runs
through the same instance and placement contract. Keys distinguish glyph ID, instance,
raster lane and lane-specific parameters including size and subpixel phase where relevant.
Frame leases keep submitted pages alive through GPU completion. A generation change invalidates
stale references after reload, eviction or device recovery.

| Raster lane | Workload and contract |
| --- | --- |
| Hinted Coverage | Small UI text at a known device scale uses hinted coverage at the target size. |
| Canonical SDF/MTSDF | Scalable labels use canonical distance fields with an explicit distance range and padding. |
| PixelCrisp | Pixel art uses integer alignment and nearest sampling at supported integer scales. |
| BitmapFontAdapter | Authored pages retain channel masks, kerning, top-left UVs and baseline-relative Y-up bearings. |

Slug is an optional specialized pass for workloads that justify its own cost and platform checks.
The four standard lanes operate independently of it. Custom shaders consume the selected lane's
coverage and preserve its blending contract.

### Shaping-first cook and Web delivery

1. Enumerate stable locale and chapter corpora with their fallback stacks, axis coordinates,
   feature sets and language metadata. Report uncovered visible scalars in sorted order.
2. Shape complete runs with the original fonts. Record clusters, selected faces, glyphs,
   advances and offsets. Preserve the substitution and positioning closure needed by each run.
3. Use `skera` offline to subset before atlas baking. Record glyph remapping, versioned cook
   settings and the subset digest. Repeat shaping on the subset with identical inputs.
4. Require second-pass parity after ID remapping. Resolve any mismatch before publishing.
   Bake static pages from the verified subset and bind each page to its content digest,
   subset identity, instance, glyph mapping and raster parameters.
5. Ship directly readable SFNT data and pages in immutable, digest-addressed HTTP segments.
   Wasm requires zero WOFF2 decoding. The boot closure includes eager dependencies. Deferred
   products stay independently requestable even within one source. OPFS is a later optional
   cache for verified bytes. Cold HTTP delivery works on its own.
6. Web export and scene boot select `wasm_standard()` (96 MiB input/decode and 128 MiB
   resident output). Constrained clients select `wasm_constrained()` and qualify the same
   closure against that budget. Desktop policy remains independent.

### Enforced release gates and measured telemetry

These mechanical gates apply when admitting each corresponding capability. Existing boundary
checks and Phase 1A tests cover foundational contracts. Later capabilities require the listed
positive and negative controls before release. A missing exercise cannot count as a pass.

| Gate | Required evidence |
| --- | --- |
| G1 Identity | Validate every face including a corrupt second directory. Check shared bytes, stable IDs, reordered axes and invalid coordinates. |
| G2 Bitmap fidelity | Compare all three encodings on identical metrics and reject malformed, duplicate, oversized and out-of-page records. |
| G3 Shaping parity | Compare complete original and subset runs including fallback, clusters and positioning. Include joining scripts, combining marks and an intentionally broken subset. |
| G4 Raster and residency | Exercise each claimed lane with visible glyphs. Verify reference pixels, bounded eviction, generation invalidation and in-flight leases under pressure. |
| G5 Delivery | Inspect the actual boot closure and deferred requests on a cold cache. Reject budget overflow, corrupt digests and unintended eager locale loads. |
| G6 Profile purity | Inspect resolved native and Wasm graphs and shipped artifacts. Keep asset codecs GPU-free, lean profiles Fret-free and offline subsetters and WOFF2 decoders out of Wasm. |

**Measured** telemetry records corpus size, missing scalars, fallback frequency, per-lane cache
hits, evictions, upload bytes, peak residency, time to first readable frame and shaping latency
percentiles. Report corpus, device, scale, locale and cache state with each sample. Faster frames
or smaller bundles cannot compensate for missing glyphs or skipped workloads.

## Consequences & Trade-offs

Shared identity allows cook and runtime to agree on a face without a UI dependency. Hybrid
residency keeps startup proportional to the entry scene. The costs include two shaping passes,
subset mapping metadata, lane-specific tests and coordination with Fret on the shared API.

## Considered Options

- **Hybrid pages with shared shaping** preserve authored output and support unforeseen strings.
- **Static-only scalar atlases** miss contextual glyphs and unbounded player input.
- **Dynamic-only rasterization** moves predictable work into startup and can stall first use.
- **Separate world and UI text engines** duplicate fallback, cache invalidation and shader work.
