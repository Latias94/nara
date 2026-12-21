use nara_asset::{Assets, allocate_anonymous_handle};
use nara_core::Vec2;
use nara_ecs::World;
use nara_picking::pick_mesh_2d;
use nara_render_2d::{
    Pickable2d, RenderLayers,
    mesh2d::{Mesh2d, Mesh2dAsset},
};
use nara_scene::spatial::{GlobalTransform, Transform};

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
    let transform = Transform::from_xy(8.0, -2.0)
        .with_rotation_z(0.7)
        .with_scale(Vec2::new(-2.0, 3.0).extend(1.0));
    let global = GlobalTransform::from_transform(transform);
    let layers = RenderLayers::layer(4);
    let picked = world
        .spawn((Mesh2d::new(handle), global, Pickable2d, layers))
        .id();
    let mut singular = Mesh2d::new(handle);
    singular.z_order = 42.0;
    world.spawn((
        singular,
        GlobalTransform::from_transform(transform.with_scale(Vec2::X.extend(1.0))),
        Pickable2d,
        layers,
    ));
    let inside = global
        .transform_point(Vec2::splat(0.25).extend(0.0))
        .truncate();
    let outside = global
        .transform_point(Vec2::splat(0.75).extend(0.0))
        .truncate();
    assert_eq!(pick_mesh_2d(&world, inside, layers), Some(picked));
    assert_eq!(pick_mesh_2d(&world, outside, layers), None);
    assert_eq!(pick_mesh_2d(&world, inside, RenderLayers::layer(0)), None);
}

#[test]
fn default_picking_arbitrates_mesh_triangles_and_sprite_quads() {
    use nara_core::Color;
    use nara_picking::pick_2d;
    use nara_render_2d::sprite::Sprite;

    let handle = allocate_anonymous_handle().unwrap();
    let mut assets = Assets::default();
    assets.insert(
        handle,
        Mesh2dAsset::convex_polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y], [1.0; 4]).unwrap(),
    );
    let mut world = World::new();
    world.insert_resource(assets);
    let global = GlobalTransform::from_transform(Transform::IDENTITY);
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            global,
            Pickable2d,
        ))
        .id();
    let mesh = world
        .spawn((
            Mesh2d {
                z_order: 1.0,
                alpha_mode: nara_render_data::AlphaMode::Opaque,
                ..Mesh2d::new(handle)
            },
            global,
            Pickable2d,
        ))
        .id();
    let layers = RenderLayers::default();
    assert_eq!(pick_2d(&world, Vec2::splat(0.25), layers), Some(mesh));
    assert_eq!(pick_2d(&world, Vec2::splat(0.75), layers), Some(sprite));
    world.get_mut::<Mesh2d>(mesh).unwrap().z_order = -100.0;
    assert_eq!(pick_2d(&world, Vec2::splat(0.25), layers), Some(sprite));
    world.get_mut::<Mesh2d>(mesh).unwrap().layer = 1;
    assert_eq!(pick_2d(&world, Vec2::splat(0.25), layers), Some(mesh));
}

#[cfg(feature = "image-runtime")]
#[test]
fn hydration_reloads_evicted_mesh_and_image_products() {
    use std::time::{Duration, Instant};

    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetStates, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };
    use nara_core::Color;
    use nara_render_2d::mesh2d::{Mesh2dPlugin, Mesh2dSource, Mesh2dSourceHydrationPlugin};
    use nara_render_core::image::{
        ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePlugin,
    };
    use nara_render_data::AlphaMode;

    let mesh = Mesh2dAsset::try_rect(Vec2::ONE, [1.0; 4]).unwrap();
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    let mesh_ref =
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let image_ref =
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000002".parse().unwrap());
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_product_path(mesh_ref), mesh.encode_cooked().unwrap())
        .unwrap();
    files
        .insert(
            &asset_product_path(image_ref),
            image.encode_cooked().unwrap(),
        )
        .unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        ImagePlugin,
        Mesh2dPlugin,
        Mesh2dSourceHydrationPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        [
            (mesh_ref, NpakEntryKind::Mesh2d),
            (image_ref, NpakEntryKind::Image),
        ],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let mesh_handle = load_asset_product_sync::<Mesh2dAsset>(world, mesh_ref).unwrap();
    let image_handle = load_asset_product_sync::<ImageAsset>(world, image_ref).unwrap();
    let entity = world
        .spawn(Mesh2dSource {
            mesh: mesh_ref,
            texture: Some(image_ref),
            tint: Color::WHITE,
            alpha_mode: AlphaMode::Opaque,
            z_order: 0.0,
        })
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let previous = app.world().get::<Mesh2d>(entity).unwrap().clone();
    assert_eq!(previous.mesh, mesh_handle);
    assert_eq!(previous.texture, Some(image_handle.into()));

    let world = app.world_mut().unwrap();
    let mesh_version = world
        .resource::<AssetStates>()
        .version(mesh_handle.id())
        .unwrap();
    let image_version = world
        .resource::<AssetStates>()
        .version(image_handle.id())
        .unwrap();
    assert!(
        world
            .resource_mut::<Assets<Mesh2dAsset>>()
            .remove(mesh_handle)
            .is_some()
    );
    assert!(
        world
            .resource_mut::<Assets<ImageAsset>>()
            .remove(image_handle)
            .is_some()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        if world
            .resource::<Assets<Mesh2dAsset>>()
            .get(mesh_handle)
            .is_some()
            && world
                .resource::<Assets<ImageAsset>>()
                .get(image_handle)
                .is_some()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "evicted products were never reloaded"
        );
        std::thread::yield_now();
    }
    let world = app.world();
    let states = world.resource::<AssetStates>();
    assert!(states.version(mesh_handle.id()).unwrap() > mesh_version);
    assert!(states.version(image_handle.id()).unwrap() > image_version);
    assert_eq!(world.get::<Mesh2d>(entity), Some(&previous));
    assert_eq!(
        world.resource::<Assets<Mesh2dAsset>>().get(mesh_handle),
        Some(&mesh)
    );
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
    use nara_render_data::AlphaMode;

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
    let mesh = Mesh2dAsset::try_rect(Vec2::ONE, [1.0; 4]).unwrap();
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
        alpha_mode: AlphaMode::Opaque,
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
