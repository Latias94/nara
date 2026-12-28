# ADR-017: Production Audio DAG, Game-Grade UI/Input, Unified Lifecycle SSOT & Causal Observe (DW-9)

- **Status**: Accepted
- **Date**: 2026-12-28

## Context & Decision Drivers

Shipping 2D, 3D, and cross-platform WebGPU games require a production audio mixer beyond fixed
static subtracks, game-grade gamepad/touch/focus/settings/dialogue UI ergonomics on pinned
`fret@b1dae56a`, deterministic rollback reconciliation across presentation cues, a single
authoritative window/surface/audio lifecycle state machine, and privacy-safe causal diagnostics
within Nara's strict shipping, zero-alloc callback, `root src/ <= 1,500`, and MCP `< 8,192 B`
budgets.

## Decision Outcome

### Zero-`unsafe` Kira Main-Track Audio DAG, `MusicDirector` & NAMX v1 (`nara_audio`, `nara_cook`)

- **Unified Main-Track Renderer**: Retired Kira per-bus `add_sub_track`/`add_send_track` routing in
  favor of a single Kira main-track `AudioRenderEffect` fed by lock-free `rtrb = "0.4.1"` rings
  (512 command slots + 32 critical reserve + 256 retirement slots). Replacing legacy `UnsafeCell`
  and `AtomicPtr` channels with safe `rtrb` lets `crates/nara_audio/src/lib.rs` enforce
  `#![cfg_attr(not(test), forbid(unsafe_code))]` while maintaining `0` callback heap
  allocations/deallocations/reallocations on both Mock and real CPAL output.
- **Compilable Acyclic `AudioMixGraph` & `NAMX v1`**: Evolved `NAMX v1` in place
  (`"nara.audio-mix.graph.namx.v1"`, zero `NAMX v2` decoders or `legacy-*` shims) with dry/aux
  routing, same-block external sidechain ducking, 960-frame latency-aligned hot-reload with
  monotonic bus-slot generations, runtime mute/base-mastering preservation across structural swaps,
  `ProductionSafe` `-1.0 dBFS` / `5 ms` lookahead mastering limiter, safe-silence degradation when
  sample-rate switches exceed lookahead/DSP budgets, unified `VoiceAdmissionPool` (128 physical +
  16 retiring + protected dialogue + physical streaming decoder leases), and shared Cook/Validate
  static-vs-streaming capability checks (rejecting unplayable streaming stingers across built-in,
  cached, external, and runtime paths).
- **Interactive Music, Acoustics & Browser Unlock**: `MusicDirector` uses `u128`-rational beat/bar
  quantization (`0` cumulative drift across 1,000 transitions at 44.1 kHz / 127 BPM), preserves
  fading-out stem phase, wires NAMX `loop_start`/`loop_end`/`markers`, and validates request
  generations before consuming prefetched streams. Fixed-step 3D acoustics unifies `gameplay_rays_per_tick`
  across native/Wasm and checkpoints fixed acoustic budget/material state; `OPEN` materials skip
  occlusion and `AudioAcousticQuality::Disabled` clears cached attenuation. Browser output adds
  `PendingAudioIntents` (preserving `AudioClipBank` polyphony), `AudioEpoch(NonZeroU64)`, and an
  allocation-free `worklet.test.mjs` contract.

### Unified `PresentationCueReconciler` & Decoupled AI Delivery Ledger (`nara_app`, `nara_audio`, `nara_input`, `nara_ai`)

- **Shared Rollback Presentation SSOT (`nara_app::presentation_cue`)**: Extracted one pure-data,
  `#![forbid(unsafe_code)]`, 16,384-entry `PresentationCueLedger` / `PresentationCueReconciler`
  (batch replay intervals, empty-tick revocation, waiting-vs-playing distinction, confirmed-only
  gating, tombstone retention, idempotent `settle_confirmed`) consumed by both
  `nara_audio::AudioRollbackReconciler` (5-tick PCM parity + receipt-backed `duplicate_starts`) and
  `nara_input::HapticsMixer` (explicit `end_replay_fence()`, pre-suppression hardware stop, and
  zero replay hardware submits).
- **`nara_ai` Delivery Decoupling (Refining ADR-015)**: Decoupled local `Delivery` ledger capacity
  from deterministic `AiRuntime::advance()`/`self.fault` (eliminating `AiError::EffectLedgerFull`
  slow-peer divergence), exposed `ledger_pressure_events` via `ObserveView::Ai`, and reused native
  `krisix 0.1.0` `Kernel::canonical_digest()` and opt-in `StageDigestBuffer` (`simulation_digest`
  domain `nara.ai.simulation.v3`).

### Game-Grade Input, Focus, Virtualized UI & Dialogue (`nara_input`, `nara_ui`)

- Unified `BindingEvaluator`, `InputCancellationBarrier` + same-frame rebind invalidation,
  shared executable-binding validation across navigation/recovery/rebind, `ConfirmConvention`
  sync, `PromptResolver`, `CapturePolicy`, `InputCorrelationLedger`, generational multi-touch
  `VirtualControls`, and `HapticsMixer` (Native + Web) with zero new `#[allow(...)]`.
- Added atomic `MenuFocusCoordinator` (inheriting parent modal `BlockLower` across nested menus
  and gating keyboard, pointer, touch, and World UI routing), `UiCollectionSource` on pinned
  `fret-base::{VirtualAxis, NodePool, ReadingAnchor}` (`O(V)` projection, monotonic-generation
  non-ABA `RowLease`, activation-time lease capture, boundary auto-reveal), `PromptCatalog`, and
  `DialoguePresentation` (`AfterShaping` CJK/Emoji/ZWJ zero re-shaping + presentation-bound
  choice/skip commands).

### Single Production `LifecycleStateMachine` SSOT & Privacy-Safe Causal Observe (`nara_window`, `nara_render_host`, `nara_dev_runtime`)

- **Production SSOT**: `WindowPlugin` owns one authoritative `LifecycleStateMachine` resource and
  drains `PlatformLifecycleBridge` (`pop_platform`/`pop_audio`/`pop_receipt` + `request_recovery`),
  bridging `AudioPlugin::service_audio_lifecycle` without duplicate queues. `nara_render_host`
  routes surface/device recovery, persistent `Timeout`/`Occluded` backoff, explicit primary
  `Exhausted` errors, and single-use `PresentationPermit` (`A -> B -> A`) through that same
  machine (verified by 37,449 exhaustive prefixes, 512 × 256 hostile sequences, 16/16 native GPU
  tests, and real Vulkan `dw9_cross_track::lifecycle_gpu`). `LifecycleTestHost` attaches to the
  world's authoritative machine via weak port.
- **Option B Causal Observe**: Embedded bounded causal telemetry (`<= 4,096 B` summary,
  `<= 8,191 B` focused causal) into existing views with zero new `ObserveView` variants and
  byte-identical frozen `mcp/tools/schema.rs` (`8,191 B` critical ID / `8,185 B` worst compact
  ID), pre-store privacy allowlist (8 sentinels zero-leak), per-endpoint multi-seat UI snapshots,
  namespaced synthetic touch/gamepad incarnations, client-bound synthetic IME, atomic batch
  preflight, and `test.*` fault exclusion from `replay_records`.

## Manifest & Platform Qualification Boundaries

- Promoted already-locked `rtrb = "0.4.1"` to `[workspace.dependencies]` + `nara_audio` and
  enabled Wasm-only `web-sys` `VisibilityState`/`VisualViewport` in `nara_window` (zero new
  packages, `cargo deny` 4× ok, single `wgpu = "=30.0.2"` across all 3 lockfiles).
- Verified on Windows RTX 4090 (Rust `1.100.0`, Vulkan + CPAL + Node Worklet) and Wasm32
  compilation (`full-2d`/`full-3d`, `net-rollback`, both reference games). Live browser
  WebAudio/AudioWorklet gesture unlock, Linux software-Vulkan CI execution, and physical iOS/Android
  mobile hardware remain explicit follow-up qualification boundaries.

## Considered Options

- **Keep `LifecycleStateMachine` as a test-host-only model beside ad-hoc `winit`/`desktop.rs` timers**.
  Rejected after first-principles audit; unifying production hosts onto the model-checked machine
  eliminates split-brain recovery drift.
- **Keep separate rollback cue ledgers inside `nara_audio` and `nara_input`**.
  Rejected; promoting pure-data `PresentationCueReconciler` to `nara_app` gives Audio, Haptics, and
  future VFX one shared rollback contract with zero extra dependencies.
