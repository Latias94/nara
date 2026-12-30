# ADR-011 AI-Native Runtime Sessions, CLI & Composable Creation

**Status** Accepted (Pre-1.0 Roadmap: Waves 99C–104; refines ADR-001, ADR-005, ADR-006, ADR-008, ADR-009)

## Context

Nara ships lean Rust games without a scripting VM, native Rust `dylib` hot-unloading, or
cookie-cutter aesthetic presets. Autonomous coding agents and human developers still need the
rapid iteration loop of live offscreen execution, machine-readable engine contracts, Cargo/Clippy-
grade diagnostics, honest hot reload, and composable procedural creation primitives across 2D,
HD-2D, and 3D games—without leaking development tooling into shipping profiles.

## Decision

### 1. Acyclic Dev Crate Split & Shipping Purity
- Keep `nara_project::dev_session` native-only under `workflow` (keeping required workspace DAG
  depth `<= 7`), alongside `nara_dev_runtime` (winit/wgpu-free NDC1 host & subsystem provider
  traits), `nara_dev_capture` (actual-game & offline AOV/SoM/contact-sheet capture depending on
  owning renderers, never root `nara`), `nara_texture_gen`, and `nara_geometry_gen` (both pure-CPU
  crates over `nara_asset_formats`).
- Keep `nara_dev_*`, `nara_project`, `nara_editor*`, `nara_asset_authoring`, `nara_ui/ui-inspect`,
  probe workers, contract generators, and authoring JPEG/WebP/HDR/EXR decoders strictly out of
  `headless`, `2d`, `3d`, `full-2d`, `full-3d` (native & Wasm), starters, and shipping reference
  games. Extend `ci/check_boundaries.py` DAG checks to root `Cargo.toml`, `tools/nara_shot`, and
  optional edges.

### 2. Single-`main()` Session Spine (`headless` / `offscreen` / `windowed`)
- Resolve `DevLaunchConfig` inside `DefaultPlugins::build()` before plugin expansion so one game
  binary runs transparently in `headless`, `offscreen`, or `windowed` mode.
- In `offscreen`, install a logical `WindowPlugin` + `PrimaryWindowId`, `AudioPlugin::mock()` by
  default, and `SupervisedOffscreenRunner` over `RenderFramePacket::with_image_target()`, enabling
  full `ScreenOverlay` Fret HUD presentation and synthetic pointer/keyboard/semantic UI input.
- Split readiness into `simulation_ready`, `content_ready`, and `first_output_ready`. Keep NDC1
  strictly 1:1 with its supervisor (`nara_project::dev_session` or `nara_editor_core`) with one revocable
  exclusive mutation lease and non-blocking paused maintenance pumping.

### 3. CLI discovery, diagnostics and 14-tool MCP
- Derive help, shell completions and `nara help --json` from the same clap command tree.
  Daily commands are `new`, `check`, `run`, `build`, `export`, `clean` and `codegen`.
  Use `inspect`, `find` and `explain` for discovery, and `asset`, `ui`, `verify`, `replay`,
  `capture`, `session` and `mcp` for domain operations. Retired commands have no aliases.
- Resolve `-p` / `--project` against the caller directory, falling back to `NARA_PROJECT_ROOT`
  then `.`. Keep explicit output paths and replay logs relative to the caller. MCP binds a project root.
- Preserve root JSON payloads and add a `receipt` to mutations for retry and recovery decisions.
- Standardize global flags (`--project`, `--format human|short|json|json-lines`, `--json`,
  `--color`, `-q`/`-v`, `--deny-warnings`, `--trusted`) and exit codes (`0` pass, `1` failure,
  `2` usage, `3` trust/infra). Collect all independent errors in one pass with compiler-grade
  spans, `applicability`, and `nara explain <code>`; disable ANSI on non-TTY pipes and write
  progress strictly to `stderr`.
- Consolidate MCP into 14 orthogonal tools (`nara_find`, `nara_inspect`, `nara_session`,
  `nara_observe`, `nara_run`, `nara_patch`, `nara_sync`, `nara_capture`, `nara_events`,
  `nara_read`, `nara_edit`, `nara_asset`, `nara_verify`, `nara_checkpoint`) with `tools/list < 16 KiB`,
  at least 4 KiB spare for the escaped-ID fixture, single-copy JSON payloads, enforced `<= 4 KiB` summary / `<= 16 KiB` focused caps, and
  non-blocking background execution for slow operations.

### 4. Machine Contracts, Isolated Probe Worker & Honest Reload/Capture/Rollback
- Publish a concise root `llms.txt` and `nara find` catalog (stable Rust `syn` extractor + owning
  crate descriptors + external-consumer compile gates, 4 WESL/WGSL shader ABIs, `@fret(1)` kit,
  honest asset capabilities, and registered `RuntimeAction` descriptors).
- Run untrusted `nara asset probe <path>`, `nara inspect asset <asset>`, and read-only `plan` in a short-lived
  isolated read-only subprocess with parent-enforced Job Object / rlimit caps (`512 MiB` RAM,
  `3s` CPU / `5s` wallclock, `64 MiB` main / `128 MiB` closure), returning `resource_limit` with
  partial header facts on breach. Open untrusted metadata through a dedicated metadata-only path.
- Unify hot reload under one `nara_asset` coordinator exposing `observed | applied | presented`
  with `ok | partial | rejected | timed_out` and 5-layer provenance (`Request -> Product ->
  Consumer -> Renderer -> Output`).
- Drive multi-camera `nara_capture` from one immutable extraction snapshot with isolated diagnostic
  `ViewId`/TAA state, 2D + HD-2D cutout + skinned + `MultiMesh3d` Entity-ID/SoM (`(session_epoch,
  LiveEntityAddress(SceneInstanceId, EntityUuid), instance_index, instance_revision)`), single-
  image contact sheets, `"why invisible?"` diagnostics, and GPU-free `nara_ui/ui-inspect`.
- Gate `field_revert` to paused same-tick field edits; require plugin compatibility AND explicit
  checkpoint/lifecycle coverage admission for `simulation_rollback` (defaulting destructive trials
  to disposable sessions).

### 5. Authoring Transactions, Identity Ergonomics, Extensibility & Windows Rebuild
- Unify multi-directory atomic file transactions in `nara_asset_authoring::transaction` over
  `nara_core::fs::journal`. When `nara_editor` is open, it owns authoring writes; agents request a
  scoped write lease over Editor Control IPC checking dirty tabs, Inspector drafts, Undo, and
  managed `src/generated/*.rs` files (falling back to proposals on conflict).
- Support `nara asset mv <source> <destination>` (preserving UUID), `nara asset cp <source> <destination>` (minting fresh UUIDv7), safe
  `nara check --fix` (`MachineApplicable` only), and Git/NIC1-backed duplicate-UUID and rename hints.
- Execute trusted project extensions (custom importers, post-import plan rules, custom `verify`
  rules, explicit `nara codegen`) via a project host helper over versioned `ExternalImporterBridge`
  v1 bound to actual helper binary BLAKE3 digests; untrusted reads never execute project code, and
  watchers never reverse-invoke `codegen`.
- Stage Windows rebuild candidates as immutable executables with bound content/digests, verify
  Job exit before promotion, and support dual-mode (`regression` / `reconstruction`) resumable
  replay to tick `T` with `T+1` continuation verification.

### 6. Composable Creation Primitives (Zero Aesthetic Presets)
- Build `nara_texture_gen` (periodic noise/fBm/Worley, SDFs, `Canvas2d`, height-to-normal, ORM,
  2D bevel-normal & `LightSurface2d` packers), `nara_geometry_gen` (`MeshBuilder3d`, `Profile2d`,
  sweeps, ribbons, surface scatter), `nara_audio::synth` (`AudioClip::from_*_f32` + deterministic
  oscillators/noise/ADSR/filter), and one shared CPU `ModelBounds3d`/`ModelPlacement3d` resolver.

## Consequences

Nara stays static Rust with zero scripting VM, zero DLL unloading, and zero shipping bloat while
giving AI agents and engineers deterministic offscreen loops, single-pass Cargo/Clippy diagnostics,
compact `< 16 KiB` MCP schemas, safe multi-file authoring, and composable 2D/HD-2D/3D creation.

## Verification

Enforce 12 CI gates covering shipping/DAG purity, external-consumer contract anti-rot, 5-layer
`reload_sync` provenance, non-polluting multi-camera capture, control-plane responsiveness,
transaction crash & Editor arbitration, Windows multi-generation rebuild + `T+1` replay, isolated
probe bomb resistance, analytical texture/audio oracles, clean-dir media placement parity, `< 16 KiB`
MCP wire budgets, and helper binary-hash trust isolation, plus blind agent Benchmarks A–G.
