#![cfg(feature = "sprites")]

use nara_asset::{Assets, allocate_anonymous_handle};
use nara_core::Vec2;
use nara_ecs::World;
use nara_render_2d::{
    Pickable2d, RenderLayers,
    mesh2d::{Mesh2d, Mesh2dAsset},
    pick_mesh_2d,
};
use nara_scene::spatial::{GlobalTransform2d, Transform2d};

#[test]
fn picking_uses_transformed_triangles_instead_of_their_bounds() {
    let handle = allocate_anonymous_handle().unwrap();
    let mut assets = Assets::default();
    assets.insert(
        handle,
        Mesh2dAsset::convex_polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y], [1.0; 4]).unwrap(),
    );
    let mut world = World::new();
    world.insert_resource(assets);
    let transform = Transform2d::from_xy(8.0, -2.0)
        .with_rotation(0.7)
        .with_scale(Vec2::new(-2.0, 3.0));
    let global = GlobalTransform2d::from_transform(transform);
    let layers = RenderLayers::layer(4);
    let picked = world
        .spawn((Mesh2d::new(handle), global, Pickable2d, layers))
        .id();
    let mut singular = Mesh2d::new(handle);
    singular.z_order = 42.0;
    world.spawn((
        singular,
        GlobalTransform2d::from_transform(transform.with_scale(Vec2::X)),
        Pickable2d,
        layers,
    ));
    let inside = global.transform_point(Vec2::splat(0.25));
    let outside = global.transform_point(Vec2::splat(0.75));
    assert_eq!(pick_mesh_2d(&world, inside, layers), Some(picked));
    assert_eq!(pick_mesh_2d(&world, outside, layers), None);
    assert_eq!(pick_mesh_2d(&world, inside, RenderLayers::layer(0)), None);
}

#[cfg(feature = "image-runtime")]
#[test]
fn hydration_requests_the_exact_mesh_product_and_keeps_runtime_overrides() {
    use std::time::Duration;

    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };
    use nara_core::Color;
    use nara_render_2d::mesh2d::{Mesh2dPlugin, Mesh2dSource, Mesh2dSourceHydrationPlugin};
    use nara_render_core::image::ImagePlugin;
    use nara_render_data::AlphaMode2d;

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        ImagePlugin,
        Mesh2dPlugin,
        Mesh2dSourceHydrationPlugin,
    ))
    .unwrap();
    let source_id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let reference = AssetProductRef::named(source_id, "triangle").unwrap();
    let missing = AssetProductRef::primary("0193a100-1111-7000-8000-000000000002".parse().unwrap());
    let mut files = MemoryAssetSource::new();
    let mesh = Mesh2dAsset::quad(Vec2::ONE, [1.0; 4]).unwrap();
    files
        .insert(
            &asset_product_path(reference),
            mesh.encode_cooked().unwrap(),
        )
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        [(reference, NpakEntryKind::Mesh2d)],
    ))
    .unwrap();
    load_asset_product_sync::<Mesh2dAsset>(app.world_mut().unwrap(), reference).unwrap();
    let source = Mesh2dSource {
        mesh: reference,
        texture: None,
        tint: Color::WHITE,
        alpha_mode: AlphaMode2d::Opaque,
        z_order: 2.0,
    };
    let entity = app.world_mut().unwrap().spawn(source).id();
    let managed = app.world_mut().unwrap().spawn(source).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let handle = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle(reference)
        .unwrap();
    assert_eq!(app.world().get::<Mesh2d>(entity).unwrap().mesh, handle);
    let tint = Color::rgb(0.5, 0.0, 0.0);
    app.world_mut()
        .unwrap()
        .get_mut::<Mesh2d>(entity)
        .unwrap()
        .tint = tint;
    app.world_mut()
        .unwrap()
        .get_mut::<Mesh2dSource>(entity)
        .unwrap()
        .mesh = missing;
    app.update_with_delta(Duration::ZERO).unwrap();
    let current = app.world().get::<Mesh2d>(entity).unwrap();
    assert_eq!(current.mesh, handle);
    assert_eq!(current.tint, tint);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Mesh2dSource>();
    app.world_mut()
        .unwrap()
        .entity_mut(managed)
        .remove::<Mesh2dSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<Mesh2d>(entity).is_some());
    assert!(app.world().get::<Mesh2d>(managed).is_none());
}
