# Your first 2D game

The 2D starter opens a desktop window and spins a sprite in front of a camera authored in RON.
Use Rust 1.100.0 or newer. From a Nara checkout, install the CLI and generate a project in a new
directory.

```text
cargo install --locked --path crates/nara_cli --bin nara
nara new ../my-game --nara-checkout .
cd ../my-game
nara check
cargo run
```

The folder name becomes the Cargo package name. The generated manifest links to the checkout and
enables `desktop`, `source`, and `schema` by default. `nara run --source --trusted` also builds and launches the
source-mode game. Close the window or press Ctrl+C in the terminal to stop it.

## Choose a 2D profile

The starter splits its features into `desktop`, `source`, and `schema` for the CLI workflows.
Its `source` feature mounts assets through `nara_cook` with `2d` and `source-preview`.
For a hand-written Cargo project, choose the Nara profile that matches how you plan to run it.

| Nara feature | Use |
| --- | --- |
| `dev-2d` | Desktop prototyping with `load_image`, WESL shaders, 2D navigation baking, GPU timestamps, and a debug HUD. |
| `full-2d` | Desktop or browser shipping with cooked assets and device audio. Linux uses ALSA by default. |
| `2d` | Headless 2D runtime slice with physics and rendering APIs. It does not install a desktop window host. |

Set `default-features = false` on the `nara` dependency when selecting a runtime profile. When
depending on a local Nara checkout with `desktop-winit`, add its vendored `winit` patch to your
workspace root manifest. Cargo only applies patches declared at the consuming workspace root.
`nara new --nara-checkout` writes this patch for you. Adjust the path for your checkout layout.

```toml
[patch.crates-io]
winit = { path = "../nara/vendor/winit" }
```

Use `dev-2d` to prototype with `load_image` and `UiDocument::new`. When migrating a code-first
HUD from `dev-2d` to `full-2d`, compile `.fret` sources to `.fretb` bytecode with
`nara build ui hud.fret --out hud.fretb` (or `nara::ui::compile_fretb` under `ui-source`) and
load them with `UiDocument::from_fretb` (which auto-binds declared externs and actions, with
`from_fretb_with_bindings` available as an explicit allowlist). In the generated starter, `source`
enables project-asset preview. For shipping cooked projects, resolve assets through `AssetServer`
and mount HUDs with `mount_ui_asset` or `UiOverlay::from_asset`. From the starter directory, run
`cargo check --no-default-features --features desktop` before exporting.

On Linux, standalone games opt into native evdev gamepads with
`DefaultPlugins::new("My Game").with_process_owned_gamepad(true)` (pass `false` to disable
rumble); Windows, macOS, and browser Wasm enable gamepads automatically.

## Edit the scene and prefab

Open `assets/main.scene.ron` and change the `game.Spin` component's `radians_per_second` to `2.0`.
Run the game again. The scene mounts `assets/sprite.prefab.ron`, which defines the sprite's size,
tint, starting transform, and PNG. Edit the prefab to change those defaults across its instances.
Set the local pose with `nara.Transform` and use the optional `nara.RenderOrder2d.sub_order`
to adjust inherited painter order. In Rust, use `Transform::from_xy` for a planar pose and
`set_xy` to move it while preserving geometric Z.
Keep a source file and its `.meta` sidecar together when renaming or moving it. The sidecar UUID
is the identity used by scene and prefab components. Update `[delivery].scenes` if an entry uses
the old path.

**Supported source formats.** Use PNG images, WAV, Ogg Vorbis (`.ogg`), or Opus (`.opus` or `.ogg`)
audio. KTX2 images require a custom importer. Author scenes and prefabs in RON and HUDs in `.fret`.

```text
nara inspect scene main.scene.ron --json
nara inspect asset sprite.prefab.ron --json
nara inspect schema refresh --trusted
```

The game and the schema exporter call `register_game_components` in `src/lib.rs`. Register a new
scene component there after deriving `Component` and `Schema`. `nara inspect schema refresh --trusted` updates
`.nara/derived/schema/authoring.json`. Use `nara inspect schema` to read the cached catalog. `--trusted` runs the
project's Cargo and Rust code.

## Add movement and an action

In `src/main.rs`, import `nara::prelude::*` and call `add_controls(&mut app)?` in `build_app` after
installing `DefaultPlugins`. `wasd` binds a two-dimensional move action. The starter's sprite
carries `Spin`, so the filter limits movement to that entity.

```rust
use nara::prelude::*;
# #[derive(Component)]
# struct Spin;

fn add_controls(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let mut bindings = ActionMapBuilder::gameplay();
    bindings.wasd("move")?.bind_key("reset", KeyCode::Space)?;
    app.insert_resource(ActionMaps::new(bindings.build()?))?;
    app.add_systems(FixedUpdate, control_sprite)?;
    Ok(())
}

fn control_sprite(
    time: Res<FixedTime>,
    actions: Res<FixedActionState>,
    mut sprites: Query<&mut Transform, With<Spin>>,
) {
    let translation = actions.axis_2d("move") * 120.0 * time.delta_seconds();
    for mut transform in &mut sprites {
        if actions.just_pressed("reset") {
            transform.set_xy(Vec2::ZERO);
        } else {
            transform.translation += translation.extend(0.0);
        }
    }
}
```

Press W, A, S, or D to move the sprite and Space to reset its position. `FixedActionState`
retains presses and releases until the next simulation tick. If a display frame runs several
ticks, only the first receives those edges. All ticks see the current held movement. Use
`ActionState` in `Update` for display-frame actions such as menu shortcuts. The starter uses
`VirtualTime` to spin the sprite in `Update`.

For buffered jumps, insert `ActionBuffer::default().with_window("jump", Duration::from_millis(120))`
and call `consume("jump")` once the character can jump. The window advances in simulation time.

Use the Rapier character and collider APIs when adding walls or platforms. Run the platformer
from the engine checkout. [Fixed-step example](../../examples/first_game.rs) ·
[Platformer example](../../examples/platformer_demo.rs)

```text
cargo run --locked --example platformer_demo --no-default-features --features 2d,desktop-winit
```

Set `DefaultPlugins::with_physics_2d_ppm` before installing plugins when transforms and collider
sizes are in pixels. `Lighting2d` defaults to white ambient. Lower the camera's ambient light
when adding `PointLight2d` so local lights stand out.

```rust
use nara::prelude::*;

# fn setup() -> Result<(), Box<dyn std::error::Error>> {
let mut app = App::new();
app.add_plugins(DefaultPlugins::new("My Game").with_physics_2d_ppm(32.0))?;
let world = app.world_mut()?;
world.spawn((Camera::flat_2d(), Lighting2d { ambient: Color::rgb(0.15, 0.15, 0.2) }));
world.spawn((PointLight2d::default(), Transform::from_xy(64.0, 32.0)));
# Ok(())
# }
```

## Persistent saves

Register a typed slot during setup. Look up the registered slot in `Res<SaveManager<Progress>>` or
`ResMut<SaveManager<Progress>>` via `get("progress")` / `get_mut("progress")`, read its latest
verified `snapshot()` to resume, and call `checkpoint(value)` to store a new snapshot. On WebGPU,
call `nara::save::install_web_save_backend` before starting the app.

```rust
use nara::prelude::*;

#[derive(Clone, Schema)]
#[schema(id = "game.Progress", version = 1)]
struct Progress { level: u32 }

fn register_saves(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    app.register_save_slot(SaveManagerConfig::<Progress>::for_app("my-game", "progress")?)?;
    Ok(())
}

fn save_progress(mut saves: ResMut<SaveManager<Progress>>) {
    if let Some(slot) = saves.get_mut("progress") {
        let next_level = slot.snapshot().map_or(1, |saved| saved.level + 1);
        let _ = slot.checkpoint(Progress { level: next_level });
    }
}
```

## Choose startup assets and export

`nara.toml` identifies delivery assets by path or UUID. Development, desktop export, and Web
export all start at `[delivery].scenes[0]`. Use `boot_assets` for dependencies the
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
nara check --fix
cargo generate-lockfile
nara build cook --trusted
nara build export --out ../my-game-desktop --trusted
```

Cook expands prefabs and writes `.nara/derived/cook/game.npak` and the segmented delivery files. Cook and Export
read source assets and sidecars. `nara check --fix` creates missing sidecars for supported
files and reports their UUIDs. Export builds with Cargo defaults disabled, the game binary's required
features, and `--locked`. Commit `Cargo.lock` and update it when you change dependencies. Use
`--unlocked` to let Cargo update the lockfile or `--force` to bypass the incremental import cache.
Place `game.npak` next to the exported executable when distributing on desktop.

For WebGPU, install `wasm32-unknown-unknown` with `rustup target add` and install the
`wasm-bindgen-cli` version reported by Export. Serve the entire output directory on localhost or
HTTPS and open it in a WebGPU-capable browser.

```text
nara build export --target web --out ../my-game-web --trusted
python -m http.server --directory ../my-game-web
```

## Check a cooked build

Use `nara check --scenes` to check scene structure and delivery references. Install the GPU
helper from the engine checkout to capture the cooked scene and verify its runtime entity budget.

```text
cargo install --locked --path tools/nara_shot --bin nara-shot
```

From the game directory, run

```text
nara capture --offline --out first-frame.png --json
nara verify budget --scene main.scene.ron --trusted --max-entities 250
```

Use `--strict` when the probe loads every component and dependency in the scene. The standard
preview reports a skipped row for the starter's `game.Spin` component.

Night Relay demonstrates authored rounds, camera follow, input rebinding, and checkpoint saves.
[2D showcase](../../README.md#2d-showcase) · [Night Relay](../../reference-game/README.md)
