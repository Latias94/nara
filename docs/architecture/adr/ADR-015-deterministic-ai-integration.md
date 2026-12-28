# ADR-015: Deterministic AI Integration (`krisix 0.1.0`), Hardened Rollback Coverage, and Pragmatic Determinism

- **Status**: Accepted
- **Date**: 2026-12-27

## Context & Decision Drivers

Complex tactics, action-RPG, and large-scale crowd games need utility decision making, spatial
influence/flow fields, bounded EQS, HTN planning, and crowd kinematics without leaking authoring
compilers into shipping or Wasm binaries, breaking rollback admission honesty, exceeding the
`< 8 KiB` MCP tool schema ceiling, or imposing determinism ergonomics taxes on single-player games.

## Decision Outcome

### Opt-In `nara_ai` Crate and Offline Cook Boundary (`nara_ai`, `nara_cook`, `nara_asset_core`)

- `crates/nara_ai` (`#![forbid(unsafe_code)]`, GPU- and window-free) integrates crates.io
  `krisix`, `krisix-spatial`, `krisix-htn`, and `krisix-crowd` (`0.1.0`) behind opt-in root
  features (`ai`, `ai-spatial`, `ai-htn`, `ai-crowd`).
- Stock profiles (`default`, `2d`, `3d`, `full-2d`, `full-3d`) and both reference games strictly
  exclude `nara_ai` and `krisix*`. Explicit AI shipping profiles (`full-2d/full-3d + ai-*`) inherit
  the full dimension, asset, and platform shipping bans and forbid `krisix-cook`, `ron`, `notify`,
  and `nara_asset_authoring` on native and `wasm32-unknown-unknown`.
- Authoring `.ai.ron` assets route through `crates/nara_asset_core/src/classification.rs` to
  `NpakEntryKind::AiBundle` (tag `36`). Native `nara_cook/ai` compiles `.ai.ron` offline via
  `krisix-cook`, enforces symbol-length, structure-count, diagnostic-count, and cumulative byte
  bounds before emitting diagnostics, verifies primary product kind and built-in importer version on
  cold import, cache hit, and receipt verification, caps external `AiBundle` reads at `16 MiB`
  before file allocation, and validates shipping bundles directly through
  `AiBundleLoader::default().decode` plus 32-bit address-space safety checks.

### Hardened Rollback Coverage, Atomic AI Checkpoints, and Settlement Discipline (`nara_app`, `nara_ai`)

- `App::register_fixed_checkpoint_for_plugin::<T>(plugin)` verifies that `plugin` is installed,
  forbids a plugin build/finish hook from attesting coverage for another plugin, and binds each
  `T::KEY` to a single owner so unrelated or bare checkpoints cannot forge rollback admission.
- `FixedCheckpoint::try_capture_components` returns `FixedCapturedComponents` with fallible capture
  (`FixedCheckpointError::CaptureFailed`) and optional read-only restore `preflight`, ensuring
  unpublished or faulted runtimes fail at capture time and mismatched worlds reject before clock or
  resource mutation without tainting the world.
- `AiRuntime` uses `DeterministicFpGuard` on every simulation and codec boundary, maintains a
  monotonic off-branch settlement watermark so restored anchors never re-deliver settled
  `DeferredUntilSettlement` effects, prunes `DeduplicatedEdge` records strictly by settlement
  watermark (recording local `ledger_pressure_events` backpressure without faulting deterministic
  `advance()`, as refined by ADR-017), stages effect routing before fallible
  `stage`/`capture` steps, validates/pre-allocates matching slots before portable `AiSnapshot`
  (`KRISIXCP`) publish, and propagates fixed-step failures via `BevyError::error` while clearing
  published effects, observations (`AiObserveStatus::Faulted`), and debug overlays.

### Bounded AI Observation and Zero-`krisix` Editor Overlays (`nara_dev_runtime`, `nara_render_frame`, `nara_editor*`)

- `AiObserveSnapshotSource` separates Core `AgentId` rows from `CrowdUnitId` rows (zero cross-space
  collisions), preserves multi-channel decisions with optional winning scores (including HTN
  external proposals and `None` renewals), leaves unsampled crowd neighbors as `None`, and
  precomputes sorted channel indices so `ObserveView::Ai` queries run in `O(limit + log N)` under
  `4 KiB` / `16 KiB` wire budgets while keeping MCP `tools/list` strictly `< 8,192 B`.
- Root `ai` forwards `nara_dev_runtime?/ai` weakly so `ai + dev-agent` activates `ObserveView::Ai`
  without pulling `nara_dev_runtime` into shipping `ai` builds.
- `AiPlugins` splits `AiPlugin` (`Checkpointable`) from `AiOverlayPlugin` (`PresentationOnly`).
  `AiOverlaySnapshot` carries `AiOverlayPlane::{Xy, Xz}` in `nara_render_frame`, shared by runtime
  extraction, `nara_editor_viewport_wgpu`, and `nara_editor` (`ToggleAiOverlay`) with zero `krisix`
  or `nara_ai` dependencies in the editor.

### Pragmatic Determinism Contract (Engine-Wide)

- **Strict spine, free leaves**: Authoritative simulation crates (`nara_physics*` Baryx, `nara_ai`,
  `nara_nav`, `nara_animation` root motion) stay internally bit-deterministic and CI-verified;
  presentation, VFX, camera smoothing, and editor tooling stay free of determinism overhead.
- **Zero-tax default gameplay APIs**: Nara does not force dual-world splits, fixed-point math, or
  `HashMap` bans on single-player games.
- **Opt-in rollback verification**: Games requiring multiplayer rollback or replay opt into
  `FixedCheckpoint`, `RollbackCoverage`, and deterministic replay/SyncTest verification.

## Consequences & Trade-offs

- Delegating shipping validation in `nara_cook/ai` directly to `AiBundleLoader::default().decode`
  eliminates Cook-vs-runtime drift (such as HTN dynamic target checks and spatial tile-pool page
  ceilings) at the cost of an opt-in native-only `nara_cook/ai -> nara_ai` edge that never enters
  `2d`, `3d`, shipping, or Wasm graphs.
- Enforcing single-owner checkpoint registration breaks retroactive hijacking of bare checkpoints
  for plugin coverage; callers covering a plugin register a dedicated plugin-owned checkpoint type.

## Considered Options

- **Standalone determinism manifesto with engine-wide user `HashMap` bans and forced `SimWorld`/`ViewWorld` split**.
  Rejected as over-engineering that penalizes single-player ergonomics without solving implicit
  gameplay coupling; rollback admission, `FixedCheckpoint`, and SyncTest testing provide opt-in
  safety without taxing non-rollback games.
- **Rewriting `nara_nav` dynamic tiles inside Wave 111**.
  Deferred cleanly so the deterministic runtime navigation microkernel evolves independently in
  `hodox` and plugs into the same `FixedCheckpoint` + `RollbackCoverage` slot later.
