# ADR-016: `reelback 0.2.0` Multiplayer Unification & Deterministic Vertical Slice (DW-5 Native & Portable Core)

- **Status**: Accepted
- **Date**: 2026-12-28

## Context & Decision Drivers

Nara previously maintained bespoke pre-1.0 networking (`nara.net.v1`, `NRBK`, custom UDP, `SimTransport`,
and a standalone rollback session) that duplicated transport framing, rollback rings, snapshot delta
compression, and interest management while lacking a single-world Baryx CoW bridge, AI settlement
coordination, and three-mode topologies. With `reelback = "0.2.0"` published on crates.io, Nara must
replace its bespoke netcode cleanly without `legacy-*` shims, dual rollback histories, shipping profile
leakage, `root src/` growth (`1,500 / 1,500`), or MCP `tools/list` regression (`< 8,192 B`).

## Decision Outcome

### Clean Pre-1.0 Replacement & Dependency Boundaries (`nara_net`, `nara_physics{2,3}d`, `nara_dev_runtime`)

- Retired and deleted all 18 bespoke `nara.net.v1` / `NRBK` / custom UDP / `SimTransport` / legacy
  rollback session and replication modules outright. `nara_net` (`#![forbid(unsafe_code)]`, GPU-,
  window-, Fret-, editor-, `web-sys`-, and production-`nara_ai`-free) builds directly on crates.io
  `reelback`, `reelback-core`, `reelback-relay`, `reelback-trace`, and native-only `reelback-udp`
  (`=0.2.0`, `default-features = false`). Native `nara_net/ws` enables `reelback-ws/webpki-roots` for rustls WSS.
- `postcard` and `nara_reflect/postcard` are narrowed strictly to `nara_net/rollback` so bare
  `nara_net` and `rooms` remain lightweight. Stock profiles (`default`, `headless`, `2d`, `3d`,
  `full-2d`, `full-3d`) and both reference games exclude `nara_net` and `reelback*`.
- All three lockfiles preserve unique crates.io `wgpu = "=30.0.2"`, `verim = "0.4.3"`,
  `wasm-bindgen = "0.2.131"`, and `web-sys = "0.3.108"`, verified by `ci/check_boundaries.py` and
  `cargo deny --workspace --locked check` (with scoped `CDLA-Permissive-2.0` admission for
  `webpki-roots` used by `reelback-ws`).

### Single Rollback History, Single-World `BaryxHost2d/3d` & Atomic AI Settlement

- **Timeline SSOT (`nara_net::timeline`)**: Checked mapping `BeforeFrame(F) -> FixedTime(F + 1) ->
  CompletedTick(F)`, with settled horizon `CompletedTick(T)` advancing Nara/Krisix `Tick(T + 1)` and
  Mode B patch boundary `BeforeFrame(T + 1)`.
- **Single-World Physics (`nara_physics2d/3d`, opt-in `reelback` feature)**: `BaryxStorage::{Standalone,
  Networked(Box<BaryxHost<NaraBaryxDriver>>)}` keeps one live Baryx world per dimension with CoW
  `BaryxSnapshot2d/3d` capture/preflight/restore/recycle inside `CheckpointParticipant`, atomic
  `Entity <-> EntityKey <-> BodyId` lifecycle, complete companion + `RBBX2D01`/`RBBX3D01` portable
  validation, 2D PPM meter conversion, single Host floating-origin shift, logical `Quarantine` distinct
  from ECS `Disabled`, and 3-zone `reconcile_committed_body` achieving `0` unintended wakes on sleeping
  stacks during `SkipNoOp`.
- **Atomic AI Settlement & Digest Split (`nara_ai`)**: `AiSnapshotLease::simulation_digest()` hashes
  deterministic simulation state and pre-filter effect intent while excluding off-branch delivery queues,
  settlement watermark, and `EffectLedger`. `AiRuntime::settle_and_publish()` builds and validates the
  full candidate lease before infallibly publishing state, hooked into `nara_net` via decoupled
  `SettlementHook` (zero `nara_net -> nara_ai` production dependency).
- **Deterministic Inputs & Cross-App Portable Envelopes (`nara_app`, `nara_net`)**: `QuantizedInputFrame`
  uses unit-disk lattice `Axis2d` quantization, `NaraInputPredictor` strips one-shot edges/messages on
  both confirmed and default paths, pre-commit MTU & per-player seat checks run before irreversible queue
  writes, and `NARA_PORTABLE_V1` installs into a fresh candidate `App` via validated
  `FixedClockSnapshot::try_from_parts` + `App::import_fixed_clock` before atomic swap.

### Three-Mode Topologies, Presentation Isolation, Headless MCP Telemetry & Vertical Slice

- **Mode A (`ArenaHost`)**: Single-poller demux over `ArenaRoom` + `RollbackBackend` + `HostManifest`
  handshake + authenticated reconnect with a matching checksum basis and settled prefix at the
  first missing frame (otherwise checkpoint resync) + `SettlementCoordinator` + RAII `into_session().close(&mut sim)`.
- **Mode B (`AuthorityServerHost`/`AuthorityClientHost`)**: `ServerRoom`/`ClientRoom` + bounded
  `AuthorityCutV1` (1–64 shards, 32-cut cap resync escalation) + `AuthoritativeSession`
  + `execute_authoritative_reconcile` (`EffectReconcile::Custom`) +
  `drain_invalidated_authoritative_patches` -> `AuthorityClientHost::rewind` + squared-radius `SpatialGridInterest`
  + rollback-safe `Quarantine`.
- **Mode C (`RelayServerHost`/`RelayClientHost`)**: Independent relay host loop over `reelback-relay`
  with 1,016 B usable fast-lane payload, lease renewal/migration safety, topology-barrier write/AI
  freeze, and periodic self-contained recovery.
- **Chunked Bulk UDP & Presentation**: Application-level BLAKE3-verified chunked bulk framing bridges
  multi-megabyte portable/RBBX snapshots across `reelback-udp`'s 256 KiB reliable message cap.
  `VisualSmoothing2d/3d` stays strictly presentation-only (zero simulation `Transform` writeback).
- **MCP Option B (`nara_dev_runtime`)**: Root `net` forwards `nara_dev_runtime?/net` weakly; a single
  shared `ObserveView::Perf` handler (`any(render-data, net)`) and `ObserveView::Status.network` report
  bounded (`<= 1 KiB` summary, max 8 peers / 8 components, `null` for unknown, zero PII/raw inputs)
  network telemetry without touching `mcp/tools/schema.rs` (`8,191 B / 8,192 B` critical-ID guarded).
- **High-Pressure Proof**: `pressure_arena` and `tests/ai_net_pressure.rs` verify 360-tick Modes A/B/C,
  4×5 naturally settled Baryx 3D sleeping stacks (`0` wakes on `SkipNoOp`), `576/576` exactly-once AI
  settled effects, real `reelback-udp` loopback, 30/60/144 Hz vs headless parity, and exact 1-tick
  localization at Nara tick 137 (`CompletedTick(136)`).

Mode B sends `0x47` and a 32-byte readiness fingerprint binding protocol version, schema and layouts.
The four-byte reply is `[0x48, version, target_buffer_ticks, max_future_ticks]`. The later
`HostManifest` carries the schema table fingerprint separately. Under `PiggybackOnState` a
36-byte input ACK prefix starting with `0x55` can precede the full `0x54` batch.
See [wire formats](../wire-formats.md) for field sizes and fallback behavior.

## Browser Transport & Remaining Deferred Scope (Wave 120 Update)

Wave 120 adds unified `FramedEndpoint<D>` (retiring `UdpEndpoint`), native `reelback-ws` /
`reelback-webtransport-native` drivers, bounded `ArenaHost` settled checkpoint resync,
`RollbackFrameBudget`, the standalone `web-sys`-isolated `nara_net_web` adapter (`BrowserVisibility` /
attempt-scoped `BrowserVisibilityHandle` over `reelback-webtransport-web`), and real Edge WebGPU
`dw5_wt` + `dw5_ws_fallback` qualification (TLS cert-pin + 401 auth rejection, Dedicated Worker CDP,
360-tick dual-end canonical digest parity at `CompletedTick(359)`, hidden-tab resync, and exact-once
WebAudio PCM proof).

The following DW-5 items remain explicitly open for a follow-up wave:
- `reelback-webrtc` and `reelback-steam` transport integration;
- live 8–64 player Native-to-Browser scale qualification and multi-peer bandwidth stress testing.

## Considered Options

- **Keep `nara.net.v1` behind `legacy-net` feature during migration**. Rejected under pre-1.0 policy;
  atomic replacement prevents dual rollback histories and wire drift.
- **Add a dedicated `ObserveView::Network` MCP enum variant**. Rejected because `tools/list` sits at
  `8,191 B / 8,192 B` for legal critical request IDs; embedding bounded telemetry in `ObserveView::Perf`
  and `ObserveView::Status` keeps zero schema growth.
