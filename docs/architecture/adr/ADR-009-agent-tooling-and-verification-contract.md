# ADR-009 Agent tooling, headless inspection, and verification contract

**Accepted on 2026-12-03**

Human authors, visual editors, AI coding agents, and CI pipelines operate on the same
project files, schema metadata, and verification contracts. Tooling exposes deterministic,
machine-readable interfaces without creating separate authoring formats or bypassing
project trust boundaries.

## Machine-readable CLI and adapter contract

- The `nara` CLI, external MCP adapters, editor automation, and CI share operation
  semantics and versioned structured diagnostics without forcing every command into one
  wrapper envelope.
- Structured diagnostics carry stable codes, severity, pipeline stage, and the source
  spans and identities relevant to the finding (`AssetId`, `AssetProductRef`,
  `DocumentId`, `ComponentTypeId`, canonical `FieldPath`, authored `EntityUuid`, or
  session-scoped `(SceneInstanceId, EntityUuid)` for live runtime diagnostics).
- When machine-readable JSON output is requested, `stdout` carries only the JSON payload.
  Progress events, human summaries, and subprocess logs stream to `stderr`.
- External agent bridges such as MCP servers attach as thin adapters over the CLI and
  optional local development channels rather than linking into shipping game binaries.

## Trust boundaries and read-only inspection

- Read-only project inspection (`inspect`, read-only asset and scene queries, and cached
  schema reads) reports missing sidecars and leaves authored files and `.nara/cache/` untouched.
  Inspection uses data reads without compiling or executing project code.
- Operations that build project code, refresh exported `ComponentSchemaCatalog` snapshots,
  launch supervised Play, or execute game-owned verification probes require explicit trust
  authorization (`--trusted` on the CLI or trusting the project in the editor).
- Authored `.scene.ron` and `.prefab.ron` files remain plain, deterministically ordered
  RON with stable UUID sidecars and ADR-004's schema versioning rules (default version one,
  explicit version on override), supporting safe text diffing, automated validation, and
  lossless round-tripping of unknown component payloads.

## Headless visual capture and deterministic verification

- `nara_project` remains free of WGPU and windowing dependencies per
  [ADR-001](ADR-001-workspace-and-dependency-law.md). Headless visual capture (`shot`)
  dispatches a standalone, toolchain-supplied, version-matched GPU capture helper that
  renders cooked archives through `nara_render_core`'s offscreen image pipeline. Any
  project-supplied verification probe requires explicit trust even when prebuilt.
- Visual captures declare explicit camera parameters, target dimensions, frame or
  fixed-step count, and color conversion, and record adapter and graphics backend
  provenance alongside the rendered image.
- Verification separates exact simulation determinism from GPU rasterization checks:
  - Fixed-step simulation replay verifies input logs and per-tick game-supplied digests,
    reporting the first diverging tick and recording seeds and scene or cook fingerprints
    when the game uses them.
  - Visual checks compare rendered images against explicit per-scene tolerance budgets
    paired with adapter and backend metadata rather than bit-exact cross-GPU hashes.
