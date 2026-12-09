use nara_app::App;
use nara_asset::{AssetPlugin, AssetProductRef, AssetServer, Assets};
use nara_core::Vec2;
use nara_render_3d::Render3dPlugin;
use nara_scene::spatial::Spatial3dPlugin;
use nara_world_3d::{
    FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource,
    World3dPlugin,
};
use std::sync::Arc;

#[test]
fn source_hydration_tracks_residency_settings_revision_and_removal() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Spatial3dPlugin, Render3dPlugin, World3dPlugin))
        .unwrap();
    let reference =
        AssetProductRef::primary("0193f990-1111-7000-8000-000000000001".parse().unwrap());
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<Heightfield3dAsset>(reference)
        .unwrap();
    let entity = world
        .spawn((
            Terrain3dSource {
                heightfield: Some(reference),
                lod_rings: 5,
                ..Default::default()
            },
            FoliageField3dSource {
                heightfield: Some(reference),
                seed: 42,
                ..Default::default()
            },
        ))
        .id();
    app.update().unwrap();
    assert!(app.world().get::<Terrain3d>(entity).is_none());
    assert!(app.world().get::<FoliageField3d>(entity).is_none());
    let asset = Heightfield3dAsset::flat(3, 4, Vec2::splat(12.0), 2.0).unwrap();
    let revision = asset.generation();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<Heightfield3dAsset>>()
        .insert(handle, asset);
    app.update().unwrap();
    let terrain = app.world().get::<Terrain3d>(entity).unwrap();
    assert_eq!(terrain.lod_rings, 5);
    assert_eq!(terrain.heightfield.generation(), revision);
    let resident = terrain.heightfield.clone();
    let foliage = app.world().get::<FoliageField3d>(entity).unwrap();
    assert_eq!(foliage.seed, 42);
    assert_eq!(foliage.heightfield.generation(), revision);
    app.update().unwrap();
    assert!(Arc::ptr_eq(
        &resident,
        &app.world().get::<Terrain3d>(entity).unwrap().heightfield
    ));
    app.world_mut()
        .unwrap()
        .get_mut::<Terrain3dSource>(entity)
        .unwrap()
        .lod_rings = 3;
    app.world_mut()
        .unwrap()
        .get_mut::<FoliageField3dSource>(entity)
        .unwrap()
        .seed = 77;
    app.update().unwrap();
    assert_eq!(app.world().get::<Terrain3d>(entity).unwrap().lod_rings, 3);
    assert_eq!(app.world().get::<FoliageField3d>(entity).unwrap().seed, 77);
    let replacement = Heightfield3dAsset::flat(3, 4, Vec2::splat(12.0), 4.0).unwrap();
    let revision = replacement.generation();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<Heightfield3dAsset>>()
        .insert(handle, replacement);
    app.update().unwrap();
    assert_eq!(
        app.world()
            .get::<Terrain3d>(entity)
            .unwrap()
            .heightfield
            .generation(),
        revision
    );
    assert_eq!(
        app.world()
            .get::<FoliageField3d>(entity)
            .unwrap()
            .heightfield
            .generation(),
        revision
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Terrain3dSource>();
    app.world_mut()
        .unwrap()
        .get_mut::<FoliageField3dSource>(entity)
        .unwrap()
        .heightfield = None;
    app.update().unwrap();
    assert!(app.world().get::<Terrain3d>(entity).is_none());
    assert!(app.world().get::<FoliageField3d>(entity).is_none());
}
