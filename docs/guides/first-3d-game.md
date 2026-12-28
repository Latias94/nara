# Your first 3D game

The 3D starter builds a spinning beacon from a RON scene, a prefab, and a Rust component. Use
Rust 1.100.0 or newer. Generate it from the engine checkout.

```text
cargo install --locked --path crates/nara_cli --bin nara
nara new ../beacon --template 3d --nara-checkout .
cd ../beacon
nara check
nara run --source --trusted
```

`cargo run` uses the same source-mode defaults. Change `game.Turntable.radians_per_second` in
`assets/main.scene.ron` and relaunch. The starter uses a shared `register_game_components` function
for the game and `nara inspect schema refresh --trusted`. Enable `editor-play` for the editor to launch a snapshot
of the current scene. [Native editor guide](native-editor.md)

## Launch a 3D scene

In a game manifest, depend on Nara from the engine checkout.

```toml
nara = { path = "../nara", default-features = false, features = ["full-3d"] }
```

`3d` includes physics, rendering, input, and `scene-cooked`. `DefaultPlugins::new` installs
`ScenePlugin` for loading packaged scenes. Add `desktop-winit` for a minimal native windowed game.
`full-3d` adds the window host, world features, GI (`gi-3d`), navigation, audio, UI, and save support.
On Linux it uses ALSA through `audio-device`; enable `audio-pipewire` for native PipeWire, and call
`DefaultPlugins::new("First 3D Game").with_process_owned_gamepad(true)` to opt into standalone evdev
gamepads.
`dev-3d` enables source asset import, WESL compilation, navigation baking, and GPU diagnostics
for development. Use the shipping profile when distributing cooked assets.

Cargo applies patches from the consuming workspace root. When building against a local Nara
checkout, point that root at the same vendored `winit` used by the engine.

```toml
[patch.crates-io]
winit = { path = "../nara/vendor/winit" }
```

```rust,no_run
use nara::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("First 3D Game"))?;
    let world = app.world_mut()?;
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::X4;
    world.spawn((
        camera,
        Transform::from_translation(Vec3::new(0.0, 0.0, 5.0)),
        EnvironmentMap::try_equirectangular(2, 1, vec![[0.1, 0.12, 0.16]; 2])?,
    ));
    world.spawn(DirectionalLight { shadows_enabled: true, ..Default::default() });
    let mesh = Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?);
    world.spawn((mesh, StandardMaterial::matte(Color::rgb(0.1, 0.5, 0.9), 0.65)));
    app.run()?;
    Ok(())
}
```

The camera and `DirectionalLight` look along their local `-Z` axes. Set their poses with
`Transform`. The same component describes model and camera poses in mixed 2D and 3D scenes,
with `GlobalTransform` publishing the composed affine through the hierarchy.
Add a `PointLight` for light in all directions or a `SpotLight` for a cone.
Choose a range and enable their shadows when needed. Supply a linear HDR panorama or six
cubemap faces to the camera's `EnvironmentMap` to light and reflect the scene.
The default 3D tone mapper is AgX. See the [shader and rendering guide](shaders-and-rendering.md)
for material hooks, post-processing, and custom passes.

## Import a model and ship it

**Supported source formats.** Use PNG images, WAV, Ogg Vorbis (`.ogg`), or Opus (`.opus` or `.ogg`)
audio, and GLB, glTF, OBJ, PLY, or STL models. KTX2 images require a custom importer. For HDR
image-based lighting, use a procedural sky or pass linear RGB pixels to
`EnvironmentMap::try_equirectangular`, for example from a custom HDR KTX2 decoder.

Use `dev-3d` to prototype with `load_image`, `compile_material_3d_wesl`, and `UiDocument::new`.
To ship code-first Fret HUDs under `full-3d`, compile `.fret` files into `.fretb` bytecode with
`nara build ui hud.fret --out hud.fretb` (or `nara::ui::compile_fretb` under `ui-source`) and
mount them via `UiDocument::from_fretb` (with optional `UiLivePreviewMode::Live` transactional
bindings). The starter's `source` feature enables project-asset preview. Shipping builds use
`AssetServer` to resolve cooked assets and `mount_ui_asset` or `UiOverlay::from_asset` for cooked
HUDs. Run `cargo check --no-default-features --features desktop` from the starter directory before
exporting.

For natural worlds, GI, and stylized optics under `full-3d` / `dev-3d`, see `MeshBuilder3d`,
`EnvironmentFrame3d` / `EnvironmentHistory3d`, `Terrain3dSource` + `TerrainMaterialSet3d`,
`River3d` + `HydrologyField3d` + `WaterPlanarReflectionRig3d`, `SurfaceAccumulation3d`,
`HeroCloudVolume3d` + `CloudWeatherMap3d`, `DdgiVolume3d` + `GiDirtyRegion3d` + `GiEmissiveProxy3d`,
`CameraLens` + `LensTrack`, and `examples/ghibli_seasons/`. For multiplayer replication and
deterministic rollback over `reelback 0.1.0`, enable `net`, `net-ecs`, `net-rollback` (plus
`net-simnet`, `net-relay`, `net-udp`, or `net-baryx-3d` for `ArenaHost`, `AuthorityHost`, and
`RelayHost`).

Place a `.glb` under your project's `assets` directory. Register it in `model.glb.meta` with a
stable UUID. Use its UUID in a `ModelScene3dSource` component. `[delivery]` roots in `nara.toml` can also use
paths such as `model.glb`. `nara check --fix` can create a default Baozi sidecar.

```ron
AssetMeta(id: "90c89863-4739-4c7b-b84d-36028a063298", importer: "nara.baozi", settings: ())
```

Cook and export from the game directory. The standard CLI and the starter's `nara_cook` source
preview both enable Baozi. Use `--trusted` to let Cargo run the project's schema exporter.
Cook and Export read source assets and sidecars. Use `nara check --fix` to create missing
sidecars. Commit `Cargo.lock` for locked export. `--unlocked` allows Cargo to update it.

```text
nara inspect asset model.glb --json
cargo generate-lockfile
nara build cook --trusted
nara build export --out ../beacon-desktop --trusted
```

Mount `.nara/derived/cook/game.npak` with `nara::scene::cooked::boot::project_cooked_archive` and
`open_scene_archive` to prefetch boot assets.
Install the cooked loaders in the app.
Load the primary `ModelAsset` by UUID and attach `ModelScene3d` to spawn its mesh parts and rig.
The spawned model exposes its cooked clips through `ModelAnimations::named`. Relay Vault's
[pilot setup](../../reference-game-3d/src/pilot.rs) shows the skinned hierarchy and its graph.

Keep `game.npak` alongside the exported executable. The 3D starter uses `[delivery].scenes[0]` as
its entry scene in development and in both exports. The archive holds runtime products and their
dependencies. Cook keys the import cache by host platform and lets an importer use that platform
when generating a product. Stock model products include a CPU upload fallback for GPUs without
BC texture support. Add `--target web` to build a static WebGPU bundle. Use `[delivery].boot_assets`
for music, menus, and other assets you load during startup.
Relay Vault cooks and preloads Vorbis and Opus from the boot pack. [Relay Vault](../../reference-game-3d/README.md)

To bake a 3D navigation surface, place a `.nav3d.ron` recipe in the asset directory and list it in
`[delivery].assets` or `boot_assets`. Cook emits the HODXBN v1 product. With `nav-3d`, load it as
`NavMesh3dAsset`, query a path through `NavMesh3dQuery`, and set the route on a `NavAgent3d`.
[Relay Vault navigation recipe](../../reference-game-3d/assets/vault.nav3d.ron)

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
    app.register_save_slot(SaveManagerConfig::<Progress>::for_app("beacon", "progress")?)?;
    Ok(())
}

fn save_progress(mut saves: ResMut<SaveManager<Progress>>) {
    if let Some(slot) = saves.get_mut("progress") {
        let next_level = slot.snapshot().map_or(1, |saved| saved.level + 1);
        let _ = slot.checkpoint(Progress { level: next_level });
    }
}
```

## Animate a rig and morph targets

Construct an `AnimationGraph` in Rust from cooked `PropertyAnimationClip` handles. Add it with
`add_asset` and attach an `AnimationGraphPlayer` to the model root. Each instance holds separate
parameters and clocks. On the same entity, attaching a graph player suspends `AnimationPlayer`
until the graph player is removed, including while the graph is paused or waiting for assets.
`Blend1DNode` interpolates adjacent linear samples. `Blend2DNode` triangulates samples and
projects exterior inputs onto the hull. Set `time_sync` to `BlendTimeSync::Phase` when the
samples are clips that should share a normalized cycle, such as Walk and Run. Their weighted
period sets the rate, and a clip entering the blend joins at the current phase. Use
`BlendTimeSync::Independent` to give each child its own clock.

Use `StateMachineBuilder` from `nara::prelude::*` to assemble named states. For example, wrap an
existing idle node and select it as the initial state.

```rust
use nara::prelude::*;

fn idle_machine(idle: AnimationNode) -> Result<AnimationNode, AnimationGraphError> {
    let mut machine = StateMachineBuilder::new();
    machine.add_state(AnimationState::new("Idle", idle))?;
    machine.build("Idle")
}
```

Add typed conditions, optional exit times, and a crossfade through `add_transition`. An
interrupted fade starts from the current blend. Each state machine can use an armed trigger once
during the update. The player clears it when the update commits.

Both animation players stage Schema-backed fields and registered prepared writers as one
transaction. Playback commits the writes, advances its clock and emits markers when the sample
is ready.
Use `register_prepared_with_rest` for a custom property that needs partial override, additive
blending, or restoration when its layer stops writing.

Use `AddLayerNode` and a `BoneMask` for an upper-body animation over locomotion. The mask selects
authored joint UUIDs. Use `BoneMask::from_subtree` to include descendants and `with_joint_weight`
to feather the result. Additive layers apply changes from the layer's time-zero sample. Override
layers interpolate toward the layer pose. When the base omits a layered field, the player uses
the field's rest value captured before its first write, and restores it when the layer disappears.
The same evaluation writes transform and indexed `MorphWeights3d` tracks.

Read `AnimationEvent` for markers such as footsteps. At each crossing the player multiplies the
clip's blend-space, layer, and crossfade weights and compares the result to the marker threshold.
The default is `0.5`. Set it to `0.33` for an evenly weighted three-clip blend, or `0.0` to
receive markers from every contributing clip. Use a
fixed-clock player with `RootMotion3d` and have the controller call `take_delta` during the fixed
step. The delta follows the rig's parent axes and scale and composes with `RootMotionDelta::then`.
`RootMotionMode::Full3d` extracts the driven translation and rotation. Select
`RootMotionMode::PlanarXZAndYaw` to drive a ground controller while the visual root keeps its
vertical motion and tilt.
