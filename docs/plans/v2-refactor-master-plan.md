# Nara and Open-GPUI v2 verification record

This record summarizes completed v2 qualification and the follow-up platform checks.
Full phase contracts, line-by-line verification logs, and measurement conditions are in Git history
for this file. The [unified engine roadmap](v0.1.0-unified-engine-master-plan.md) records the current
release gates. The [architecture overview](../architecture/overview.md) indexes the active ADRs.

| Repository | Refactor branch | v0 baseline |
| --- | --- | --- |
| Nara | `refactor/v2-clean-architecture` | `legacy/v0-imgui-reference` |
| Open-GPUI | `refactor/v2-slim-wgpu` | `legacy/v0-pre-slim` |

## Phase 0 — Preserve the baselines and reset the contracts

The v0 tags preserve the original engine, editor, and Dialogue Graph prototype. Phase 0
established the new ADRs and repository entry points while preserving the still-used benchmark
inputs and Design Kit. Later source counts use tracked project Rust, with fixtures counted separately.

## Phase 1 — Remove superseded code and contract tests

Nara retired the ImGui editor, obsolete runtime hosts, and synthetic boundary fixtures. Open-GPUI
removed obsolete platform and widget packages while retaining native text, input, and docking.
Both workspaces passed locked Windows all-feature, all-target checks on Rust 1.95.
Nara passed the Wasm core check, 1,116 core tests, 715 focused tests, and a native Night Relay
first-present probe. Open-GPUI passed 82 core utility tests, seven native WGPU examples, and the
Dockspace launch and recovery probes. The Windows runs used a GeForce RTX 4090.

| Repository | Baseline → Phase 1 packages | Baseline → Phase 1 Rust lines | Baseline → Phase 5 Rust lines |
| --- | ---: | ---: | ---: |
| Nara | 39 → 38 | 1,238,943 → 827,547 | 1,238,943 → 122,018 |
| Open-GPUI | 47 → 28 | 1,051,969 → 678,381 | 1,051,969 → 501,583 |

## Phase 2 — Unify GPU and desktop platform integration

Shared device and queue ownership and one color contract replaced the separate renderer paths.
Nara dropped from 38 to 30 workspace packages. Both Windows workspaces passed locked all-feature,
all-target checks and Nara passed 1,059 renderer and runtime tests. The DX12 shared viewport
presented a retained render in the editor and peer windows. The standalone Winit game passed six
Windows tests and presented its playable frame. Manual Windows testing exercised Pinyin composition
and commit. The full historical record describes the secondary-output limits during display tests.

## Phase 3 — Rebuild the core and project workflow

The replacement facade and crates own app scheduling, scene, input, rendering, and tooling.
Phase 3B removed the v0 runtime and reached 18 workspace packages. The locked Windows workspace
check and 1,153 tests passed. The two-window DX12 smoke exercised the shared texture on a 144 Hz
display. [Phase 3B hosted run](https://github.com/Latias94/nara/actions/runs/45775718470)

Phase 3C switched to direct render passes. Night Relay presented a 1152 × 768 frame with 110 HUD
glyphs on both DX12 and Vulkan. The all-feature, all-target check passed on Windows along with
all seven hosted jobs. [Phase 3C hosted run](https://github.com/Latias94/nara/actions/runs/45792564236)

## Phase 4 — Deliver the desktop editor workflow

The editor smoke rendered 20 authored sprites, refreshed the Rust Schema, edited and reopened
the scene, and moved the Inspector to a peer window. DX12 reused the imported viewport image
across 60 requested frames. Windows locked checks passed for the engine, editor, and integrated
viewport. The engine had 19 workspace packages and Open-GPUI had 13 at this phase.

## Phase 5 — Cut over formats and qualify delivery

UUID sidecars, compact RON, Schema, and prefab expansion shipped a dependency closure in cooked
scene and archive products. The 10,000-cell tile fixture used 27,155 bytes for the complete
scene, a 16.09× reduction against the corresponding v0-style JSON cell array.
The native editor reopened the authored scene, retained its viewport for 60 frames, presented
an edited four-shield snapshot, and supervised Pause, Step, Resume, and Stop.

- **Cooked loading.** The Windows release benchmark instantiated 1,000 entities and 10,000 packed
  cells from in-memory NSCN in 0.488 ms p50 and 0.579 ms p95 over 101 runs.
- **Incremental Cook and export.** Night Relay's 2,519-byte archive held four assets. A warm Cook
  hit all four imports and reproduced the same bytes. A standalone executable and archive ran
  the first-present and gameplay probes from a clean directory on Windows.
- **Hot reload.** The editor and supervised Play presented changes for PNG, scene, prefab,
  material, and WGSL. The review rerun at 30 Hz kept editor p95 between 144.136 and 154.510 ms
  and Play p95 between 99.231 and 99.547 ms. A same-ID source move and directory replacement
  also recovered under the Windows watcher.
- **Retained presentation.** The final 60 Hz review submitted 240 static frames per accepted
  configuration with zero GPUI draws. Combined static work was 0.637–0.679 ms p50 and
  0.799–1.057 ms p95, including the viewport callback. The original 0.5 ms combined budget
  at 120 FPS remained open. A 60-frame allocation capture recorded zero new textures or buffers.
- **Regression and hosted CI.** Open-GPUI's Windows review passed 2,854 core, Dockspace, and WGPU
  tests, plus 328 enabled platform tests. Nara passed 51 editor and viewport tests and a separate
  DX12 reuse test. Nara's seven hosted Windows and Ubuntu jobs and Open-GPUI's twelve hosted
  Windows, Linux, and macOS jobs passed at their recorded source cuts.

## Post-v2 runtime verification

### Runtime, renderer, and UI

Night Relay's fixed-step replay, CJK HUD and text entry, cooked asset loading, and standalone
DX12 and Vulkan launch passed successive Windows checks. The renderer split exercised 2D and 3D
views in a shared target, HDR, reverse-Z, texture mips, shadows, MSAA, skinning, and warm-frame
resource reuse. Hostless Fret readbacks matched 13,608 HUD pixels across backends and verified
world-panel occlusion. The independent viewport retained presentation across resize and pause.

The workspace gates later passed 1,184 regular tests on Windows, alongside native GPU probes and
Wasm runtime checks. Pipeline builds moved to a single crates.io `wgpu` 30.0.2 identity per lockfile.
The runtime profiles qualified headless simulation, dimensional rendering, and full desktop delivery.
The reference games exercised fixed-step replay, runtime input, streamed audio, and cooked assets.

### Baozi model import and standalone delivery

The Baozi adapter qualified GLB, glTF, OBJ, STL, and PLY, including companion and texture changes.
Each edit invalidated one of five imports. The native watcher kept the original handle during an
invalid OBJ reload and recovered after the source was fixed. A warm Cook hit all five imports and
produced the same 27-product, 6,982-byte archive as Export.

The standalone game measured 1,190 covered pixels per format on DX12 and Vulkan and 925 changed
skin-animation pixels for both glTF formats. Eight warm frames per format reused buffers and
textures. The focused asset, adapter, scene, and project run passed 315 tests. The locked workspace
passed 1,146 tests. [Integration notes](../architecture/baozi-and-fret-integration.md#baozi)

### Release candidate and platforms

Relay Vault's cooked reference route reached its exit after 348 ticks, verified triangle-mesh and
convex collision, and exported a 21-product archive. Windows and macOS release probes covered PBR,
Fret, native input, and retained editor presentation. WSL2 passed 1,037 selected core tests and its
lavapipe Fret readback passed reverse-Z occlusion. Native X11 Fret windows passed under Xvfb.
The macOS Metal suite passed the Fret bridge, reverse-Z picking, and the native renderer probes.

The two hosted 20-job matrices at `e417b50` passed with the Darwin process cleanup fix and Relay
Vault checks. The cache-free run took 41 minutes 48 seconds including queues, and the normal run
took 30 minutes 57 seconds. A later Windows editor check passed all 52 tests. At that cut native
Linux hardware and physical macOS GameController and CoreHaptics output remained open.

## Open-GPUI packages

| Package | Responsibility |
| --- | --- |
| `gpui` | Entities, elements, layout, events, focus, retained frames, windows, and headless testing |
| `gpui_wgpu` | Unified renderer, atlas, and external image imports |
| `gpui_platform` | Windows, macOS, and Linux native services |
| `gpui_macros` | Core derives and action macros |
| `gpui_base` | Unstyled interaction primitives |
| `gpui_docking` | Adapter to the pure Rust `dockspace` model |
