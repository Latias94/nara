# ADR-008: Agent Tooling, Headless Inspection, and Visual and Replay Verification

- **Status**: Accepted
- **Date**: 2026-12-04

## Context & Decision Drivers

Authors, AI agents, the editor, and CI need to inspect the same project and reproduce the same
results. Tooling needs a stable machine interface, bounded execution, and evidence appropriate
to both fixed-step simulation and GPU rendering.

## Decision Outcome

### Read-only inspection and diagnostics

- Use the project's deterministic RON, UUID sidecars, and Schema as the common source of truth.
  Use the same versioned scene and prefab documents and lossless unknown-component round-trip as
  the editor. See [the authoring contract](ADR-004-schema-scene-prefab-and-cook.md).
- `nara inspect project -p <project> --json` reads manifests,
  scenes, asset inventory, and cached schemas. It reports missing sidecars and can inspect Baozi
  models in memory when the importer is enabled. Inspection performs zero writes to source files,
  sidecars, or `.nara/derived/import-cache/` and executes no project code.
- Machine-readable `inspect`, `check`, `build`, `export`, `capture`, `replay`, and `verify` share a versioned
  diagnostic envelope with `schema_version`, `ok`, and `diagnostics`, plus command-specific data.
  JSON mode reserves `stdout` for the JSON payload, sends progress and subprocess logs to
  `stderr`, and returns a nonzero exit status on error. Every subcommand returns exit code `2`
  for argument parsing errors in both text and JSON modes.
- Diagnostic codes, severity, and pipeline stage stay stable. CLI `Diagnostic` records serialize
  available source paths, line/column spans, `slot`, `AssetId`, `AssetProductRef`, `DocumentId`,
  `ComponentTypeId`, and authored `EntityUuid`. `nara_cook` owns Cook and compiler diagnostics.
  Canonical `FieldPath` and session-scoped `(SceneInstanceId, EntityUuid)` belong to live runtime
  and bridge responses under [ADR-009](ADR-009-modular-plugins-and-runtime-seams.md).
- Use explicit `--trusted` or the editor's trust grant for operations that build or run project
  code, publish a refreshed Schema catalog, launch Play, or execute a game-owned probe, including
  a prebuilt probe. `nara mcp serve` uses `nara_project` workflows. The `--editor-ipc` option
  enables editor tools via the private `nara_dev_protocol` Editor Control IPC transport and requires `--trusted`.
  See [the project trust boundary](ADR-006-project-workflow-and-supervised-play.md).

### Offscreen capture

- Keep `nara_project` and `nara_cli` free of WGPU and Winit. Build the capture helper with
  `cargo build --locked -p nara_shot --bin nara-shot`. The
  headless CLI dispatches it as a separate toolchain binary, using the helper's directory as
  its working directory and checking `nara-shot <version>` via `--version` before capture.
  Supply a trusted helper via `--helper` or `NARA_SHOT_BIN`. Otherwise the CLI finds it beside
  itself or on `PATH`.
- `nara capture scene -p <project> --out <image.png>` renders a cooked scene from the project archive,
  an explicit `--archive`, or a temporary `--cook` result. The offscreen renderer uses
  `nara_render_core` and writes `srgb-straight` or `srgb-opaque` PNGs. Record the resolved camera,
  output dimensions, frame and fixed-step counts, color conversion, adapter, backend, and archive
  and image BLAKE3 fingerprints in the versioned report.
- Validate the PNG destination and protect the input archive and `--compare` image from overwrite,
  including filesystem aliases. Allow replacement of a regular PNG output. Compare RGBA channels
  with explicit limits from `--max-mean-abs-error`, `--max-outlier-ratio`, or `--max-channel-diff`.
  `--channel-tolerance` sets the per-channel threshold for counting outlier pixels.

### Deterministic replay

- Use `nara replay compare <expected.json> <actual.json>` for read-only comparison of two logs.
  `nara replay run -p <project> --trusted --log <expected.json>` executes a game-owned verification probe.
  The game consumes `NARA_REPLAY_LOG` and returns a report through `NARA_REPLAY_REPORT_OUT`.
- Reproduce fixed-step input and compare per-tick game digests. Report the first diverging tick
  and distinguish time, digest, and length mismatches. Include expected and actual provenance,
  including seeds and scene or Cook fingerprints when supplied by the game. Planned Wave 2–4
  extensions add Tier 2 cross-ISA causal/tolerance replay verification, spatial digests/queries in
  `nara inspect project`, `nara verify static` suites, and multi-camera AOV/SoM capture in `nara capture scene -o frame.png`.

## Consequences & Trade-offs

- Shared authoring files and read-only inspection let CI and agents validate the same project
  the editor opens. Trusted verification still depends on game-provided replay hooks and digests.
- Capture requires a matching helper and GPU backend. Tolerance budgets and adapter metadata let
  teams evaluate rendering regressions across hardware.

## Considered Options

- **Shared headless tooling, a separate capture helper, and fixed-step replay**. Accepted to keep
  project workflows portable and make visual and simulation evidence reproducible.
- **A separate AI-only scene format**. Rejected because a second representation would diverge
  from authoring, Cook, and the editor's schema validation.
- **Link `wgpu` and `winit` into `nara_project`**. Rejected because inspection, Cook, and project
  orchestration work headlessly and capture can use a version-matched process.
- **Bit-exact cross-GPU pixel hashes**. Rejected as regression assertions because drivers and
  rasterizers can differ within acceptable visual tolerances. Use exact digests for simulation.
