use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    model::MeshAsset,
};
use nara_core::AssetId;
use nara_scene::spatial::{Spatial3dPlugin, SpatialPlugin};

use crate::{MultiMesh3d, MultiMeshLod3d, Render3dCorePlugin};

#[test]
fn multimesh_requests_products_used_only_by_its_lods() {
    let source: AssetId = "0193f601-2100-7000-8000-000000000001".parse().unwrap();
    let products = ["middle", "far"].map(|name| AssetProductRef::named(source, name).unwrap());
    let quad = crate::geometry::quad(nara_core::Vec2::ONE).unwrap();
    let bytes = quad.encode_cooked().unwrap();
    let inputs = products.map(|product| {
        NpakInput::for_product(product, NpakEntryKind::Mesh, &bytes, NpakCompression::None)
    });
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dCorePlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let mut multi = MultiMesh3d::from_mesh(quad, Default::default());
    multi.lods = products
        .into_iter()
        .zip([10.0, 25.0])
        .map(|(product, min_distance)| MultiMeshLod3d {
            mesh: product.into(),
            min_distance,
            max_screen_fraction: None,
        })
        .collect();
    app.world_mut().unwrap().spawn(multi);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        if products.into_iter().all(|product| {
            world
                .resource::<AssetServer>()
                .get_product_handle::<MeshAsset>(product)
                .is_some_and(|handle| world.resource::<Assets<MeshAsset>>().get(handle).is_some())
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "multi-mesh LOD products did not load"
        );
        std::thread::yield_now();
    }
}

#[test]
fn fog_tracks_changes_and_only_clears_owned_components() {
    use crate::Fog3d;
    use nara_scene::components::Fog3dSource;

    let mut world = nara_ecs::World::new();
    let owned = world.spawn(Fog3dSource::default()).id();
    let runtime = world.spawn((Fog3dSource::default(), Fog3d::default())).id();
    super::hydrate(&mut world);
    for entity in [owned, runtime] {
        world.get_mut::<Fog3d>(entity).unwrap().base_height = 42.0;
    }
    super::hydrate(&mut world);
    for entity in [owned, runtime] {
        assert_eq!(world.get::<Fog3d>(entity).unwrap().base_height, 42.0);
        world.get_mut::<Fog3dSource>(entity).unwrap().mode = "invalid".into();
    }
    super::hydrate(&mut world);
    assert!(world.get::<Fog3d>(owned).is_none());
    assert_eq!(world.get::<Fog3d>(runtime).unwrap().base_height, 42.0);
    for entity in [owned, runtime] {
        world.entity_mut(entity).insert(Fog3dSource::default());
    }
    super::hydrate(&mut world);
    for entity in [owned, runtime] {
        assert_eq!(world.get::<Fog3d>(entity), Some(&Fog3d::default()));
        world.entity_mut(entity).remove::<Fog3dSource>();
    }
    super::hydrate(&mut world);
    assert!(world.get::<Fog3d>(owned).is_none());
    assert!(world.get::<Fog3d>(runtime).is_some());
}

#[test]
fn projection_only_changes_invalidate_the_camera_snapshot() {
    use crate::Camera3d;
    use nara_scene::components::{Camera3dSource, Projection3dSource};

    let mut world = nara_ecs::World::new();
    let entity = world.spawn(Camera3dSource::default()).id();
    super::hydrate(&mut world);
    world.get_mut::<Camera3d>(entity).unwrap().order = 7;
    super::hydrate(&mut world);
    assert_eq!(world.get::<Camera3d>(entity).unwrap().order, 7);
    world.entity_mut(entity).insert(Projection3dSource {
        near: -1.0,
        ..Default::default()
    });
    super::hydrate(&mut world);
    assert!(world.get::<Camera3d>(entity).is_none());
    world.entity_mut(entity).remove::<Projection3dSource>();
    super::hydrate(&mut world);
    assert!(world.get::<Camera3d>(entity).is_some());
}
