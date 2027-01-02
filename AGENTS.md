# AGENTS.md

## Verified Commands

Run from the repository root. Run one Cargo command at a time per `CARGO_TARGET_DIR` and reuse your
configured, isolated target directory. Use Rust 1.100.0 with Cargo's default multi-core build
parallelism for local verification (do not throttle builds with `CARGO_BUILD_JOBS=1`).
All verification commands below run on a standalone Nara checkout with zero sibling checkouts.

```powershell
$env:RUSTUP_TOOLCHAIN = '1.100.0'
python ci/check_boundaries.py
cargo +1.100.0 fmt --all -- --check
cargo +1.100.0 nextest run --locked
cargo +1.100.0 nextest run --locked --workspace --features nara/platform-mock,nara_video/reference-codec
cargo +1.100.0 nextest run --locked -p nara_project --features baozi-importer
cargo +1.100.0 clippy --workspace --locked --all-features --all-targets -- -D warnings
cargo +1.100.0 check --locked --target wasm32-unknown-unknown --lib --no-default-features --features full-2d
cargo +1.100.0 check --locked --target wasm32-unknown-unknown --lib --no-default-features --features full-3d
```

Bare `cargo +1.100.0 nextest run --locked` runs the slim root facade smoke. The workspace command
above includes DW-10 and reference-codec playback. Use `-p <crate>` for individual crates.
When workspace dependencies or features change, check the separately locked
consumers against the same target directory:

```powershell
cargo +1.100.0 check --locked --manifest-path reference-game/Cargo.toml --no-default-features --features desktop
cargo +1.100.0 check --locked --manifest-path reference-game-3d/Cargo.toml --no-default-features --features desktop
```

Check the active milestone's exit gates and record observed results and platform limits.

## Active Scope & Frozen Zones

- Read the strategy, architecture overview, active milestone, and governing ADRs before changing a
  boundary.
- Build reusable workflow and authoring changes in the owning crates and keep
  `nara_project/workflow` and `nara_asset/hot-reload` independent of the native `nara_editor`
  shell. Keep `nara_render_data`, `nara_project`, and `nara_import_baozi` free of `wgpu` and
  `winit`.
- Route all authoring filename suffix rules through `crates/nara_asset_core/src/classification.rs`
  (explicit `.2d`/`.3d`/`.post`/`.ui` shader roles, bare `.wesl`/`.wgsl` library modules via
  `nara.shader-lib`, `.flipbook.ron`, `.mat2d.ron`, `.ai.ron`, and explicit `.meta` required for
  unclaimed `.po`/`.csv`).
- Keep all five asset crates GPU- and window-free. Put identity and storage in `nara_asset_core`,
  NPAK read/write in `nara_asset_npak`, and payload codecs and portable sidecar parsing in
  `nara_asset_formats`. Keep native scans, watches, and caches in `nara_asset_authoring`, which
  stays outside shipping and Wasm graphs. Standalone asset watching uses only image import and file
  notifications.
- Consult `repo-ref/` as read-only reference material and keep it out of commits. Retain `vendor/winit`
  until a compatible upstream release passes the native checks in ADR-007.

## Hard Invariants

- Build from a `reference-game` or `reference-game-3d` need or a real editor workflow. Ship cooked
  data and hostless UI through the runtime profiles. `3d` installs `ScenePlugin` for cooked scene
  loading. `full-2d` and `full-3d` include `save` on all targets and IndexedDB
  (`IndexedDbSaveBackend`) on browser Wasm.
- Resolve exactly one crates.io `wgpu = "=31.0.1"` identity in each active lockfile. Keep
  `nara_editor_core` UI-framework independent and wire native widgets in the editor shell.
- Remove pre-1.0 APIs, frontends, and fixtures when their replacements land. Keep prior implementations
  in Git history and keep `legacy-*` features and compatibility shims out of the active graph.
- Fix boundaries in the owning crate through ordinary APIs. Return typed errors and release resources
  with RAII. [The boundary check](ci/check_boundaries.py) rejects `pub mod __private`,
  `__RuntimeDriverPort`, library `process::abort()`, and `mem::forget()`.
- **Enforced** gates cover shipping dependency purity, including the Dockspace ban, host and
  Wasm Play-feature and runtime WESL checks for profiles and reference games, the native full
  profiles' `web-sys` ban, and the workspace and release invariants in
  [ADR-001](docs/architecture/adr/ADR-001-workspace-and-dependency-law.md).
- **Enforced** source limits are 2,000 Rust lines in root `src/` and 100 lines in
  `examples/first_game.rs`, plus non-proc-macro workspace DAG depth caps.
- **Measured** targets emit warnings above 150 lines per ADR, 1,500 lines in root `src/`,
  45,000 production Rust lines per crate, or DAG depth above 7 required / 16 full.
  Maintain one active roadmap and use the warnings during review.

## Architecture Map

| Read for | Source |
| --- | --- |
| Product direction and reference-game priorities | [Strategy](STRATEGY.md) |
| Crate ownership and extension seams | [Architecture overview](docs/architecture/overview.md) |
| The contract governing the boundary you change | [ADR-001 through ADR-017](docs/architecture/adr/) |
| Baozi admission and Fret integration details | [Integration notes](docs/architecture/baozi-and-fret-integration.md) |
| Active milestone, exit gates, and co-development | [Unified engine roadmap](docs/plans/v0.1.0-unified-engine-master-plan.md) |
| Historical platform and workflow results | [v2 verification record](docs/plans/v2-refactor-master-plan.md) |
