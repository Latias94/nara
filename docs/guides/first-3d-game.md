# Your first 3D game

Start with [Relay Vault](../../reference-game-3d/README.md) for a complete 3D game, or use the
[PBR demo](../../examples/pbr_demo.rs) for a smaller rendering example. Use Rust 1.95 or newer.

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
Load the primary `ModelAsset` by UUID. Use its product references with `load_asset_product_sync`
to load `MeshAsset`, `Material3dAsset`, and `PropertyAnimationClip` handles. Add `Mesh3d` and
`StandardMaterial` to model instances and use the scene animation player for clips. Relay Vault's
[pilot setup](../../reference-game-3d/src/pilot.rs) shows those calls and a skinned hierarchy.

Keep `game.npak` alongside the exported executable. The archive holds runtime products and their
dependencies. Cook keys the import cache by host platform and lets an importer use that platform
when generating a product. Stock model products include a CPU upload fallback for GPUs without
BC texture support. Export builds a native release executable for the current host.
