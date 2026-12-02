# Your first 3D game

Start with [Relay Vault](../../reference-game-3d/README.md) for a complete 3D game, or use the
[PBR demo](../../examples/pbr_demo.rs) for a smaller rendering example. Use Rust 1.97.1 or newer.

## Launch a 3D scene

In a game manifest, depend on Nara from the engine checkout.

```toml
nara = { path = "../nara", default-features = false, features = ["full-3d"] }
```

Use `3d` and `desktop-winit` for a smaller desktop build. Add `scene-cooked` to load packaged
scenes and model products. `DefaultPlugins::new` installs the runtime configured by your features.

```rust
use nara::{
    asset::model::{MeshAsset, MeshAttributes},
    prelude::*,
    render_wgpu::post_process::{HdrSettings, ToneMapping},
};
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("First 3D Game"))?;
    app.insert_resource(HdrSettings { tone_mapping: ToneMapping::Aces, ..Default::default() })?;
    let world = app.world_mut()?;
    world.spawn((
        Camera3d { msaa: MsaaSamples::X4, ..Default::default() },
        Transform3d::from_translation(Vec3::new(0.0, 0.0, 5.0)),
        EnvironmentMap::equirectangular(2, 1, vec![[0.1, 0.12, 0.16]; 2])?,
    ));
    world.spawn(DirectionalLight { shadows_enabled: true, ..Default::default() });
    let triangle = MeshAsset::new(
        vec![Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, -1.0, 0.0), Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes { normals: Some(vec![Vec3::Z; 3]), ..Default::default() },
    )?;
    world.spawn((Mesh3d(Arc::new(triangle)), StandardMaterial::default()));
    app.run()?;
    Ok(())
}
```

The camera and `DirectionalLight` look along their local `-Z` axes. Set their poses with
`Transform3d`. Add a `PointLight` for light in all directions or a `SpotLight` for a cone.
Choose a range and enable their shadows when needed. Supply a linear HDR panorama or six
cubemap faces to the camera's `EnvironmentMap` to light and reflect the scene.

## Import a model and ship it

Place a `.glb` under your project's `assets` directory. Register it in `model.glb.meta` with a
stable UUID. Reference the same UUID from your scene or its `[delivery]` roots in `nara.toml`.

```ron
AssetMeta(id: "90c89863-4739-4c7b-b84d-36028a063298", importer: "nara.baozi", settings: ())
```

Cook and export from the engine checkout. Choose a new export directory. Use `--trusted` for a
project whose Cargo and Rust code you trust to run.

```text
cargo run --locked -p nara_project --features baozi-importer -- cook ../my-game --trusted
cargo run --locked -p nara_project --features baozi-importer -- export ../my-game --out ../my-game-dist --trusted
```

Mount `.nara/game.npak` with `RuntimeAssetSource::from_npak` and install the cooked loaders.
Load the primary `ModelAsset` by UUID and attach `ModelScene3d` to spawn its mesh parts and rig.
The spawned model exposes its cooked clips through `ModelAnimations::named`. Relay Vault's
[pilot setup](../../reference-game-3d/src/pilot.rs) shows the skinned hierarchy and its graph.

Keep `game.npak` alongside the exported executable. The archive holds runtime products and their
dependencies. Cook keys the import cache by host platform and lets an importer use that platform
when generating a product. Stock model products include a CPU upload fallback for GPUs without
BC texture support. Export builds a native release executable for the current host.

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

A `StateMachineNode` uses typed parameter conditions, optional exit times, and timed transitions
between its named states. An interrupted fade starts from the current blend. Each state machine
can use an armed trigger once during the update. The player clears it when the update commits.

Graph playback stages Schema-backed fields and registered prepared writers as one transaction.
An immediate custom property writer causes a `CustomPropertyWriter` error. Convert such a field
to a Schema component or register a prepared writer to drive it from a graph.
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
