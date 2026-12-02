# ADR-006 Project workflow and supervised Play

**Accepted on 2026-11-24**

Put `nara.toml`, project creation, Cargo build orchestration, Schema discovery, supervised Play,
Cook, and Export in headless `nara_project`. The `nara` CLI and desktop editor use the same project
workflow. Leave project orchestration outside the shipping game graph.

- The project manifest describes a code-first game and its asset directory. The game owns its
  runtime configuration. The CLI checks the manifest and builds the selected Cargo binary.
- Run a small project-owned Schema export entry point on demand. Load its `ComponentSchemaCatalog` from
  `.nara/schema_cache.json` and keep the last successful catalog available after a build failure.
  Replace the cache only after a successful exporter exits with a bounded UTF-8 JSON catalog.
  Cancelling a refresh stops the build or exporter and preserves the last cache before publication.
  Preserve unknown components when the cached catalog cannot describe them.
- Build the project incrementally before Play. Parse Cargo's structured diagnostics and stream
  the game's `stdout` and `stderr` into the editor Console. Leave the project's Rust code in the
  external game process. `nara_project` owns Cargo metadata and compiler-message decoding.
- Supervise the process tree with a kill-on-close Job Object on Windows and a managed process group
  on Unix. Stop and restart must terminate and reap the previous game process. Use development
  asset watching for live data changes. `nara_project` owns the native product process adapter.
- Ordinary projects launch with their normal arguments and saved data. Projects that set
  `editor.play = "snapshot"` in `nara.toml` receive a temporary authoring snapshot through
  `--editor-play PATH`. The game owns its executable world and acknowledges Pause, Resume, and
  Step once applied. Stop belongs to process supervision. Editing history and the original scene
  stay in the editor.
- List the stable IDs of the entry scenes under `[delivery]` in `nara.toml`. Cook uses that list to
  write `.nara/game.npak`. Export publishes a native executable or a WebGPU bundle alongside
  `game.npak` in a new directory. Web export uses `[delivery].web_features` when set. Each build
  adds the required features and disables Cargo defaults. The host runs `nara_schema` with the
  selected delivery features and the schema binary's required features. Release Schema cache
  keys include the host and delivery platforms, and model and other import bundles use the
  delivery platform in their import cache keys. Verify the packaged game from a clean directory
  before claiming standalone delivery.
