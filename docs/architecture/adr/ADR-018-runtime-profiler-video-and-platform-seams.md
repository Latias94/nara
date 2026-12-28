# ADR-018: Dual Human+AI Runtime Profiler, Video Playback & Platform SDK Seams (DW-10)

- **Status**: Accepted
- **Date**: 2026-12-28

## Context & Decision Drivers

Production 2D, 3D, and WebGPU games require one unified runtime telemetry model feeding the Editor
Profiler, AI/MCP `ObserveView::Perf`, and CI `verify budget` gates without leaking timestamp or
counter overhead into shipping builds; a license-safe, Wasm-ready video-to-texture pipeline without
FFmpeg/GPL taint or per-frame GPU allocation churn; and an SDK-neutral platform services layer for
achievements, cloud save reconciliation, overlays, and lobbies that preserves deterministic
rollback, `root src/ <= 1,500`, frozen `mcp/tools/schema.rs` (`< 8,192 B`), and single
`wgpu = "=30.0.2"` purity.

## Decision Outcome

### Unified Runtime Profiler & Zero-Overhead Shipping Telemetry (`nara_telemetry`, `nara_render_core`, `nara_render_host`, `nara_editor*`, `nara_project`)

- **Single Canonical Model (`nara_telemetry`, `#![forbid(unsafe_code)]`)**: Defines `FrameKey`,
  `SubmissionTicket`, `RollbackStepKey`, `Measurement<T>` (`Measured`/`Partial`/`Pending`/
  `Unavailable`/`Overflowed`), bounded `<= 48 B` `SpanRecord` pools (`<= 16 MiB`), hierarchical
  `GpuPassTree` (strict child completeness returning `None` exclusive time on incomplete subtrees),
  async 1..3-frame `SubmissionCorrelator`, `VramLedgerSnapshot`, `HitchAttribution`,
  `evaluate_budget`, `TelemetrySink`, and streaming Chrome Trace export.
- **Zero-Overhead Shipping Boundary**: Split `nara_render_host` into shipping `offscreen-runtime`
  (zero stats) and dev/test `offscreen` (`offscreen-runtime + gpu-resource-stats`), gated
  `timestamp-support`, `FRAME_WORK` TLS, `CounterPool`, `NARA_RENDER_STATS`, and external
  timestamp-capable devices out of stock shipping profiles (`2d`, `3d`, `full-2d`, `full-3d`), and
  cached timestamp policy so steady submits perform zero environment reads.
- **Dual Human + AI Consumers**: `GuardedSystem` instruments ECS schedules across thread pools with
  panic-safe TLS guards and cross-thread parent spans; dual Play IPC (`supervised.rs` +
  `DevRuntimeHost`) streams authoritative `PerfSummaryV2` into Editor Profiler and MCP
  `ObserveView::Perf` (`fit_perf` bounded to `<= 4 KiB` summary / `<= 16 KiB` detail while keeping
  `mcp/tools/schema.rs` byte-identical and `tools/list < 8,192 B`); CLI `nara verify budget` and
  Editor/MCP share `evaluate_budget` including hitch and GPU coverage gates.

### License-Safe, Wasm-Ready Video Playback & Generic Frame Images (`nara_video`, `nara_video_render`, `nara_video_web`, `nara_render_core`, `nara_ui`, `nara_cook`)

- **Clean-Room Core (`nara_video`, `#![forbid(unsafe_code)]`)**: Pure-`std` playback state machine
  with bounded `<= 3` frame ring, bounded streaming EBML/WebM demuxer, pluggable `VideoDecoder`
  trait (`MockVideoDecoder` and `NVI0` `IntraVideoDecoder` built in), three A/V clocks
  (`AudioMaster`, `FixedSim`, `ExternalWall`) with `CutsceneSyncCue`, and ECS `AudioStreamPlayback`
  generation-tagged seek/clock sampling.
- **Deferred Uncompressed Cook (`NVID v1`, `NpakEntryKind::Video = 37`)**: `.webm` routes through
  `classification.rs`; Cook streams 2 MiB chunks into uncompressed NPAK entries with Opus PTS /
  `CodecDelay` / `DiscardPadding` preservation, while `AssetServer` enforces zero-full-read
  `StreamingRequired` prechecks.
- **Zero-Alloc GPU Producer & UI Projection (`nara_render_core`, `nara_video_render`, `nara_video_web`, `nara_ui`)**:
  - `nara_render_core::PersistentImageProducer` gives any frame-producing subsystem double/triple
    buffered `ReuseCommitted` vs `Updated` GPU images with `RenderPass::frame_image_reads`,
    preflight external-target rejection, pending-verify rollback, and dormant texture cleanup.
  - `nara_video_render` lowers `convert.wesl` at build time (YUV->RGB + linear premultiplied alpha
    parity) into `VideoTexture` and `VideoCutscenePass` with `0` steady GPU allocations at 1080p.
  - `nara_ui::FrameImage` exposes generic Fret external textures (reusing physical slots and
    releasing retained owners on `begin_frame()` across visible and hidden panels).
  - `nara_video_web` bridges browser WebCodecs via zero-`web_sys_unstable_apis` inline JS,
    in-flight output quota backpressure, RAII `WebVideoFrameLease`, and `wgpu 30.0.2`
    `copy_external_image_to_texture`.

### SDK-Neutral Platform Seams, Composable Pause & Verified Cloud Sync (`nara_platform`, `nara_app`, `nara_save`)

- **Thin Core Adapter Seam (`nara_platform`, `#![forbid(unsafe_code)]`)**: Provides a `!Send`
  main-thread `PlatformHost`, capability matrix, bounded queues with fair invite vs critical
  completion polling, `OverlayStateTable`, `Schema` v1 `AchievementOutboxSnapshot`, neutral
  `JoinRequest`, and `MockPlatformAdapter`. `deny.toml` and `ci/check_boundaries.py` ban
  `ffmpeg*`, `steamworks*`, and `eos-sdk*` from the workspace.
- **Rollback-Safe Pause & Effects (`nara_app`)**: Added composable `PauseReasonSet` (separating
  `RuntimeTimeSettings.policy_paused` from explicit pause reasons so overlay/menu/MCP pause never
  clobber each other) and ABA-safe `ConfirmedEffectQueue::{prepare_through, commit_prepared,
  abort_prepared}` so achievements fire only on settled frames and survive rollback.
- **Verified 3-Way Cloud Save (`nara_save`, `nara_platform`)**: Added `export_verified_async<T>`,
  `decode_typed_snapshot_with_limits<T>`, strict CAS `ManagedSaveSlot::try_import_verified`
  (with read-only conflict refresh), `CloudSyncOwnership`, `CloudSyncLedger`, and 3-way BLAKE3
  `reconcile` + `CloudConflictResolver`.

## Dependency Purity & Qualification Boundaries

- Workspace stays within Required DAG `7/7`, Full DAG `17/17`, `root src/ = 1,500`, single
  `wgpu = "=30.0.2"` across all 3 lockfiles, `cargo deny` 4× ok, and 7 DW-10 boundary/CI gates
  (including `disabled_profiler_*` without `debug-hud` and `dw10_cross_track` CPU + GPU).
- Verified on Windows RTX 4090 (Rust `1.100.0`, Vulkan + DX12 + Node WebCodecs bridge) and Wasm32
  compilation (`full-2d`/`full-3d` and all 5 new crates). Live browser WebCodecs hardware decode,
  10-minute 1080p30 soak testing, native production AV1/VP9 decoder plugins, commercial platform
  SDK adapters, and Linux software-Vulkan CI runs remain explicit follow-up qualification items.

## Considered Options

- **Bundle FFmpeg or commercial Steam/EOS SDKs inside Nara crates**. Rejected; GPL/LGPL patent
  risk and proprietary SDK bloat violate Nara's lean MIT/Apache-2.0 shipping core.
- **Embed video decoding directly inside `fret` UI crates**. Rejected; media decoding and GPU
  texture upload belong in engine crates (`nara_video*`), while `fret` stays focused on generic
  `ExternalTextureDesc` and `TextureFit` projection.
