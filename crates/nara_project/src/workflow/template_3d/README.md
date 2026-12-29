# Nara 3D starter

Run `cargo run` or `nara run --source --trusted` from the project directory to open a window with a
spinning beacon.
`assets/main.scene.ron` mounts `assets/beacon.prefab.ron` and overrides its position and
`game.Turntable.radians_per_second`. The `source` feature hot-reloads saved scenes, prefabs, and
assets while `nara run --source --trusted` runs. The `hot-reload` feature enables `source`.
The beacon and floor use glTF meshes with embedded materials, lit by the authored scene lights.
Keep each `.meta` file with its asset when moving or renaming it.

Move with **WASD** or the **arrow keys** across the floor (W moves toward negative Z).
Press **R** to restore the starting position and orientation. Spin resumes on the next tick.
See `src/gameplay.rs` for the action bindings and fixed-step movement. Run `cargo test` to
replay a short input sequence twice without opening a window. Editor Play verifies the tick,
current and starting transforms, and spin rate during replay.

Editor Play uses the current scene snapshot. The development game receives
`--editor-play <snapshot.scene.ron>` and mounts it as the entry scene, using project assets and
prefabs. When running from outside the project, set `NARA_PROJECT_ROOT` to the directory that
contains `nara.toml` and `assets/`.

```text
nara check
nara inspect schema refresh --trusted
nara build cook --trusted
nara capture --offline --cook --trusted --out frame.png
```

Check validates the manifests and asset sidecars. Register scene components in
`register_game_components` in `src/lib.rs`. Schema refresh runs the headless exporter and updates
`.nara/derived/schema/authoring.json`. Cook writes `.nara/derived/cook/game.npak` and refreshes
that cache when trusted.
The `source` feature includes the Baozi model importer. Use `--trusted` for projects whose Cargo
and Rust code you trust to run.

## Export

```text
nara build export --trusted
nara build export --target web --trusted
```

By default exports land in `dist/host/`, `dist/web/`, or `dist/<preset>/` (pass `--out <dir>` to
override). For desktop, distribute `game.exe` (Windows) or `game` (macOS/Linux) beside `game.npak`.
For web, install the `wasm32-unknown-unknown` Rust target and the `wasm-bindgen-cli` version
reported by Export. Serve the output directory over HTTPS or localhost, for example with
`python -m http.server --directory dist/web`, and open it in a WebGPU-capable browser.
Both exports disable Cargo defaults, so the game loads cooked assets without the source importer.

Web export uses the `wasm-release` profile from `Cargo.toml` and runs `wasm-opt` when it is
on `PATH`. Set `NARA_WASM_OPT` to select a specific executable. The export includes
`game_bg.wasm.br` and `game_bg.wasm.gz`. A static host can serve these variants for requests to
`game_bg.wasm` by negotiating `Accept-Encoding` and setting `Vary: Accept-Encoding`,
`Content-Type: application/wasm`, and the matching `Content-Encoding` for compressed responses.

Set the entry scene as the first item in `[delivery].scenes` in `nara.toml`. List startup assets
referenced by Rust code in `[delivery].boot_assets` to prefetch them in both desktop and web builds.
