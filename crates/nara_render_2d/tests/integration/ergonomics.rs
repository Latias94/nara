use nara_core::{Color, Vec2, ViewportRect};
use nara_ecs::World;
use nara_render_2d::prelude::*;
use nara_render_core::RenderTarget;
use nara_scene::spatial::GlobalTransform;

#[test]
fn layered_bundles_keep_painter_order_and_entity_filters_separate() {
    let mut world = World::new();
    let layers = RenderLayers::layer(3);
    let viewport = ViewportRect::new(10, 20, 640, 360).unwrap();
    let camera = Camera::default()
        .with_target(RenderTarget::PrimaryWindow)
        .with_order(7)
        .with_clear_color(Color::WHITE)
        .without_clear_color()
        .with_viewport(viewport);
    let pose = GlobalTransform::IDENTITY;
    let mapping = camera.mapping_2d(&pose, viewport).unwrap();
    assert_eq!(Some(mapping), camera.mapping_2d(&pose, viewport));
    let zoomed = camera
        .try_with_projection(nara_render_data::CameraProjection::Orthographic {
            height: 720.0,
            zoom: 2.0,
            near: 0.1,
            far: 1000.0,
        })
        .unwrap();
    assert_ne!(mapping, zoomed.mapping_2d(&pose, viewport).unwrap());
    assert_eq!(camera.clear_color, None);
    assert_eq!(camera.viewport, Some(viewport));
    let view = world.spawn(camera.with_render_layers(layers)).id();
    let sprite = world
        .spawn(
            Sprite::default()
                .with_size(Vec2::splat(4.))
                .with_layer(9)
                .into_layered_bundle(layers),
        )
        .id();
    let coord = TileCoord::new(2, -1);
    let map = world
        .spawn(
            Tilemap::new(Vec2::ONE)
                .with_cell(coord, TileCell::new(TileIndex(5)))
                .into_layered_bundle(layers),
        )
        .id();
    let batch = world
        .spawn(
            MultiMesh2d::default()
                .with_layer(8)
                .with_visible_count(0)
                .with_lit(false)
                .into_layered_bundle(layers),
        )
        .id();
    assert_eq!(world.get::<Camera>(view).unwrap().render_layers, layers);
    assert!(world.get::<RenderLayers>(view).is_none());
    for id in [sprite, map, batch] {
        assert_eq!(world.get::<RenderLayers>(id), Some(&layers));
    }
    assert_eq!(world.get::<Sprite>(sprite).unwrap().layer, 9);
    assert_eq!(
        world
            .get::<Tilemap>(map)
            .unwrap()
            .get_cell(coord)
            .unwrap()
            .tile,
        TileIndex(5)
    );
    let batch = world.get::<MultiMesh2d>(batch).unwrap();
    assert_eq!(batch.layer, 8);
    assert!(!batch.lit);
}

#[test]
fn viewport_builders_replace_and_clear_both_overrides() {
    let pixels = ViewportRect::new(8, 8, 16, 32).unwrap();
    let normalized = nara_render_core::NormalizedViewport::quadrant(1).unwrap();
    let first = Camera::default()
        .with_viewport(pixels)
        .with_normalized_viewport(normalized);
    assert_eq!(
        (first.viewport, first.normalized_viewport),
        (None, Some(normalized))
    );
    let second = first.with_viewport(pixels);
    assert_eq!(
        (second.viewport, second.normalized_viewport),
        (Some(pixels), None)
    );
    for camera in [first, second] {
        let cleared = camera.without_viewport();
        assert_eq!(
            (cleared.viewport, cleared.normalized_viewport),
            (None, None)
        );
    }
}
