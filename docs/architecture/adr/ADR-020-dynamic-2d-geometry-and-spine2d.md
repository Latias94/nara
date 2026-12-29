# ADR-020: Generic Dynamic 2D Geometry Streams (`DynamicMesh2d`) & Opt-In `nara_spine2d` Bridge

- **Status**: Accepted
- **Date**: 2026-12-30

## Context & Decision Drivers

2D skeletal animation runtimes (such as Spine 4.3), procedural ribbons, organic spline terrains, and
clipped deformable meshes require per-frame dynamic indexed triangle submission with per-draw blend
modes, premultiplied/straight alpha selection, two-color tinting, and zero steady-state GPU buffer
allocations. Embedding Spine-specific concepts directly inside `nara_render_2d` or stock shipping
profiles would bloat unrelated games and lock Nara's 2D renderer to one skeletal format.

## Decision Outcome

### 1. Engine-Generic GPU-Free Geometry Contract (`nara_render_data::dynamic_mesh2d`)

- `DynamicVertex2d` (`#[repr(C)]`, 48 B, compile-time offset assertions) stores `position`, `uv`,
  `color` (Linear RGB light tint, straight alpha), and `dark_color` (Linear RGB dark tint;
  `dark_color[3]` encodes `0.0` Straight / `1.0` Premultiplied for the Spine-compatible two-color
  equation per ADR-003).
- `DynamicMesh2d` is a transactional, double-buffered ECS component (`begin_write()` .. `commit()`):
  failed or non-finite/out-of-range writes retain the last valid immutable `Arc<DynamicGeometry2d>`
  snapshot, reuse allocated `Vec` capacity across frames, and publish deterministic AABB bounds.
- `DynamicDraw2d` specifies `TextureRef`, optional `normal_texture` + normalized `normal_uv_bounds`,
  index subrange, `DynamicBlend2d` (`Normal`, `Additive`, `Multiply`, `Screen`), `AlphaEncoding2d`
  (`Straight`, `Premultiplied`), `two_color`, and `lit`.

### 2. Pooled 2D GPU Rendering & Order-Sensitive Tiled Lighting (`nara_render_2d`)

- `SpriteTilePass` stages all visible `DynamicMesh2d` snapshots through `RenderPassContext`'s pooled
  `FrameRingBuffer` (rejecting oversized packets atomically via `WgpuRenderError::Capacity` without
  one-shot buffer creation), preserving `0` steady-state GPU buffer/texture allocations and full
  compatibility with Pipelined 2D execution.
- `render2d/quad.wesl` adds build-time `TWO_COLOR` specialization within WebGPU Core vertex/binding
  budgets, supporting all 4×2 blend/alpha permutations, normal-map atlas clamping, and negative-scale
  tangent basis reconstruction.
- Draws using destination-dependent blends (`Multiply`, `Screen`) force strict painter-order forward
  tiled lighting so split lit/unlit replay never loses destination RGB.

### 3. Opt-In Pure-Rust Spine 4.3 Runtime Bridge (`crates/nara_spine2d`)

- `nara_spine2d` (`#![forbid(unsafe_code)]`, GPU- and window-free) wraps crates.io `spine2d = "=0.6.0"`
  behind optional `json` and `binary` features and writes directly into `DynamicMesh2d`.
- Stock shipping profiles (`default`, `headless`, `2d`, `3d`, `full-2d`, `full-3d`) and both reference
  games remain 100% free of `nara_spine2d` and `spine2d` (enforced by `STOCK_SPINE_BANS` and
  `SPINE_HOST_BANS` in `ci/check_boundaries.py`).
- Loading enforces explicit `LoadLimits` (byte, bone, slot, attachment, and atlas-page caps).
  `SpineAsset` pre-binds atlas page indices to `TextureRef` + optional normal maps + per-page
  `AlphaEncoding2d` to avoid per-frame string lookups.
- `SpinePlayer` supports `SimClock::{Fixed, Virtual, Real}`, unifies command-time and update-time
  `SpineEvent` capture with safe queue recovery on error, converts `spine2d` sRGB/PMA tints to
  ADR-003 Linear RGB straight tints, and publishes `SpineBoneSocket2d` / `SpineBonePose2d` (`Affine2`
  plus explicit shear/non-uniform-scale diagnostics).
- No new persistent `"nara.*"` wire or NPAK tags are introduced in Wave 120.

## Considered Options

- **Integrate `spine2d` directly inside `nara_render_2d`**. Rejected: couples the 2D renderer to one
  skeletal ecosystem and violates ADR-001 profile purity.
- **Create custom per-entity GPU vertex/index buffers for dynamic 2D meshes**. Rejected: causes
  per-frame allocation churn and breaks zero-steady-allocation and Pipelined 2D guarantees.
