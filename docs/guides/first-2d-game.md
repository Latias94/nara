# Your first 2D game

The 2D starter opens a desktop window and spins a sprite in front of a camera authored in RON.
Use Rust 1.97.1 or newer. From a Nara checkout, install the CLI and generate a project in a new
directory.

```text
cargo install --locked --path crates/nara_project --bin nara
nara new ../my-game --nara-checkout .
cd ../my-game
nara check
cargo run
```

The folder name becomes the Cargo package name. The generated manifest links to the checkout and
enables `desktop`, `source`, and `schema` by default. `nara dev --trusted` also builds and launches the
source-mode game. Close the window or press Ctrl+C in the terminal to stop it.

## Edit the scene and prefab

Open `assets/main.scene.ron` and change the `game.Spin` component's `radians_per_second` to `2.0`.
Run the game again. The scene mounts `assets/sprite.prefab.ron`, which defines the sprite's size,
tint, starting transform, and PNG. Edit the prefab to change those defaults across its instances.
Keep a source file and its `.meta` sidecar together when renaming or moving it. The sidecar UUID
is the identity used by scene and prefab components.

```text
nara inspect --scene main.scene.ron --json
nara inspect --asset sprite.prefab.ron --json
nara schema --trusted
```

The game and the schema exporter call `register_game_components` in `src/lib.rs`. Register a new
scene component there after deriving `Component` and `Schema`. `nara schema --trusted` updates
`.nara/schema_cache.json`. Use `nara schema` to read the cached catalog. `--trusted` runs the
project's Cargo and Rust code.

## Add movement and an action

In `src/main.rs`, import `nara::prelude::*` and call `add_controls(&mut app)?` in `build_app` after
installing `DefaultPlugins`. The two bindings share the `move.x` axis. The starter's sprite
carries `Spin`, so the filter limits movement to that entity.

```rust
fn add_controls(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let horizontal = ActionId::new("move.x")?;
    let bindings = [
        ActionBinding::key_axis(horizontal.clone(), KeyCode::KeyA, AxisDirection::Negative),
        ActionBinding::key_axis(horizontal, KeyCode::KeyD, AxisDirection::Positive),
        ActionBinding::key(ActionId::new("reset")?, KeyCode::Space),
    ];
    app.insert_resource(ActionMaps::new(ActionMap::from_bindings(bindings)?))?;
    app.add_systems(FixedUpdate, move_sprite)?;
    app.add_systems(Update, reset_sprite)?;
    Ok(())
}

fn move_sprite(
    time: Res<FixedTime>,
    actions: Res<ActionState>,
    mut sprites: Query<&mut Transform2d, With<Spin>>,
) {
    for mut transform in &mut sprites {
        transform.translation.x += actions.axis_2d("move").x * 120.0 * time.delta().as_secs_f32();
    }
}

fn reset_sprite(actions: Res<ActionState>, mut sprites: Query<&mut Transform2d, With<Spin>>) {
    if actions.just_pressed("reset") {
        for mut transform in &mut sprites {
            transform.translation = Vec2::ZERO;
        }
    }
}
```

Press A and D to translate the sprite and Space to reset its position. `FixedUpdate` runs at the
simulation timestep. The reset runs once per input frame in `Update`, where the starter also
uses `VirtualTime` to spin the sprite.
Use the Rapier character and collider APIs when adding walls or platforms. [Fixed-step example](../../examples/first_game.rs) ·
[Platformer example](../../examples/platformer_demo.rs)

## Choose startup assets and export

`nara.toml` identifies the entry scene and additional delivery assets by path or UUID. The first
scene and its immediate dependencies are loaded at startup. Use `boot_assets` for dependencies the
game resolves in code during startup, such as a HUD or a music stream. Other roots in `assets` are
included in delivery and can load on demand in the browser.

```toml
[delivery]
scenes = ["main.scene.ron"]
# After creating the Fret UI and music with sidecars:
# boot_assets = ["hud.fret", "theme.opus"]
```

`[paths].ignore` accepts `.naraignore` patterns for the project scan. Paths are relative to the
project root in ignore rules. Move the sidecar with its source if you reorganize the asset tree.

```text
nara check
nara cook --trusted
nara export --out ../my-game-desktop --trusted
```

Cook expands prefabs and writes `.nara/game.npak` with its path index and the segmented delivery
files. Export builds with Cargo defaults disabled and enables the game binary's required
features. Place `game.npak` next to the exported `game.exe` or `game` when distributing on desktop.
Use `--force` on export to bypass the incremental import cache.

For WebGPU, install `wasm32-unknown-unknown` with `rustup target add` and install the
`wasm-bindgen-cli` version reported by Export. Serve the entire output directory on localhost or
HTTPS and open it in a WebGPU-capable browser.

```text
nara export --target web --out ../my-game-web --trusted
python -m http.server --directory ../my-game-web
```

## Check a cooked build

Use `nara verify --suite static` to check scene structure and delivery references. With the
`nara-shot` helper installed, capture the first scene and check its runtime entity budget.

```text
nara shot --out first-frame.png --json
nara verify --budget --trusted --helper <path-to-nara-shot> --max-entities 250
```

Night Relay demonstrates authored rounds, camera follow, input rebinding, and checkpoint saves.
[2D showcase](../../README.md#2d-showcase) · [Night Relay](../../reference-game/README.md)
