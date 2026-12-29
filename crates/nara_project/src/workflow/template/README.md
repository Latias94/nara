# Nara 2D starter

From the project directory, run `cargo run` or `nara run --source --trusted` to open a window with a
spinning sprite. Change `game.Spin` in `assets/main.scene.ron` to adjust the speed.
The scene mounts `assets/sprite.prefab.ron`, which defines the sprite's size, tint, starting
transform, and PNG image. The development game resolves assets by their `.meta` IDs and refreshes
loaded assets and the active scene when scenes, prefabs, or asset sources change. `hot-reload`
enables the `source` feature. Move or rename an asset together with its `.meta` file to retain its ID.
The editor can also launch the current scene snapshot with the `editor-play` Cargo feature.

Move with **WASD** or the **arrow keys** in the XY plane.
Press **R** to restore the starting position and orientation. Spin resumes on the next tick.
See `src/gameplay.rs` for the action bindings and fixed-step movement. Run `cargo test` to
replay a short input sequence twice without opening a window. Editor Play verifies the tick,
current and starting transforms, and spin rate during replay.

## Export

Run `nara build export --trusted` to build a release for the current desktop platform into
`dist/host/` (pass `--out <dir>` to override). Open `game.exe` on Windows or `game` on macOS and
Linux. Distribute the executable and `game.npak` together. The game opens the archive beside the
executable, regardless of the working directory. The export builds with
`--no-default-features --features desktop` and loads the cooked scene and texture. Set the entry
scene as the first item in `[delivery].scenes` in `nara.toml`. List startup assets referenced by
Rust code in `[delivery].boot_assets` to prefetch them in both desktop and web builds.

Run `nara build export --target web --trusted` to export for WebGPU into `dist/web/` (or pass
`--out <dir>`). Install the `wasm32-unknown-unknown` Rust target and the `wasm-bindgen-cli` version
reported by Export. Serve the whole output directory over HTTPS or on localhost, for example with
`python -m http.server --directory dist/web`, then open it in Chromium or Edge with WebGPU enabled.
The browser preloads the startup asset packs before the generated Wasm module starts.
`[delivery].web_features` can override `[delivery].features` for the web build. Binary-required
features are included in both builds.

Web export uses the `wasm-release` profile from `Cargo.toml` and runs `wasm-opt` when it is
on `PATH`. Set `NARA_WASM_OPT` to select a specific executable. The export includes
`game_bg.wasm.br` and `game_bg.wasm.gz`. A static host can serve these variants for requests to
`game_bg.wasm` by negotiating `Accept-Encoding` and setting `Vary: Accept-Encoding`,
`Content-Type: application/wasm`, and the matching `Content-Encoding` for compressed responses.

## Project checks and Schema

Run `nara check` to validate the project manifest, Cargo package, and source assets. The project
manifest requires `[project]` with `name` and `version`. Tooling can read optional `[window]`
metadata (`title`, `width`, and `height`). The running app configures its window in Rust.

Register scene components in `register_game_components` in `src/lib.rs`. Run
`nara inspect schema refresh --trusted` to build `src/bin/nara_schema.rs` and update
`.nara/derived/schema/authoring.json`. Run `nara inspect schema` to read the last cached catalog.
Trust permits Cargo and project code to run.
Run `cargo run --no-default-features --features schema --bin nara_schema` to print the catalog
directly.

The Cargo manifest points at the local Nara checkout used to create this project.
