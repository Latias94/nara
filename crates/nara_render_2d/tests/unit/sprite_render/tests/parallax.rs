use crate::camera::ParallaxLayer2d;
use nara_render_core::runtime_integration::ViewEntityTransform2d;

use super::*;

#[test]
fn parallax_views_inherit_nested_offsets_and_reuse_authored_tile_geometry() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    let viewport = ViewportRect::new(0, 0, 100, 100);
    let centers = [Vec2::new(10.0, 20.0), Vec2::new(-20.0, 10.0)];
    let cameras = centers.map(|center| {
        world
            .spawn((
                Camera {
                    target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                    viewport,
                    projection: nara_render_data::CameraProjection::Orthographic {
                        height: 100.0,
                        zoom: 1.0,
                        near: 0.1,
                        far: 1000.0,
                    },
                    ..Camera::default()
                },
                Transform::from_xy(center.x, center.y),
            ))
            .id()
    });
    let parent_pose = Transform::from_xy(9.0, -1.0)
        .with_scale(Vec2::new(2.0, -1.0).extend(1.0))
        .with_rotation_z(std::f32::consts::FRAC_PI_2);
    let parent = world.spawn(parent_pose).id();
    let outer = ParallaxLayer2d {
        offset: Vec2::new(3.0, -2.0),
        factor: Vec2::new(0.5, 0.25),
    };
    let outer_pose = Transform::from_xy(100.0, 200.0);
    let outer_entity = world.spawn((outer, outer_pose, ChildOf(parent))).id();
    let transparent = world.spawn(ChildOf(outer_entity)).id();
    let inner = ParallaxLayer2d {
        offset: Vec2::new(-1.0, 1.0),
        factor: Vec2::new(-0.25, 0.5),
    };
    let inner_entity = world.spawn((inner, ChildOf(transparent))).id();
    let local = Transform::from_xy(1.0, 2.0);
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE).with_y_sort_anchor(Vec2::Y),
            ChildOf(inner_entity),
            local,
        ))
        .id();
    let mut map = Tilemap::new(Vec2::splat(2.0));
    map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    let tilemap = world.spawn((map, ChildOf(inner_entity))).id();

    let update = |app: &mut App, centers: [Vec2; 2]| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert_eq!(world.get::<Transform>(outer_entity), Some(&outer_pose));
        assert_eq!(
            world.get::<Transform>(inner_entity),
            Some(&Transform::IDENTITY)
        );
        assert_eq!(world.get::<Transform>(sprite), Some(&local));
        let parent = crate::projected_affine(&GlobalTransform::from(parent_pose)).unwrap();
        let authored = parent.transform_point2(outer_pose.xy() + local.xy());
        assert!(
            world
                .get::<GlobalTransform>(sprite)
                .unwrap()
                .translation()
                .truncate()
                .abs_diff_eq(authored, 1e-5)
        );
        let views = world.resource::<ExtractedViews>().as_slice();
        let queued = world.resource::<QueuedSpriteItems>().as_slice();
        let chunks = cameras
            .into_iter()
            .zip(centers)
            .map(|(camera, center)| {
                let (index, view) = views
                    .iter()
                    .enumerate()
                    .find(|(_, view)| view.camera_entity == camera)
                    .unwrap();
                let anchor = parent.transform_point2(outer.offset + inner.offset)
                    + center * outer.factor
                    + center * inner.factor;
                let sprite_center = anchor + parent.transform_vector2(local.xy());
                let transform =
                    world.resource::<ViewEntityTransform2d>().0(world, sprite, view).unwrap();
                assert!(transform.translation.abs_diff_eq(sprite_center, 1e-5));
                assert_eq!(transform.matrix2, parent.matrix2);
                let sprite_item = queued
                    .iter()
                    .find(|item| item.view_index == index && item.entity == sprite)
                    .unwrap();
                let mapping = view.mapping_2d().unwrap();
                assert!(
                    sprite_item
                        .instance
                        .center
                        .abs_diff_eq(mapping.world_to_clip(sprite_center), 1e-5)
                );
                assert!(
                    (sprite_item.world_sort_y
                        - (sprite_center + parent.transform_vector2(Vec2::Y)).y)
                        .abs()
                        < 1e-5
                );
                let tile_item = queued
                    .iter()
                    .find(|item| item.view_index == index && item.entity == tilemap)
                    .unwrap();
                let tile_center = anchor + parent.transform_vector2(Vec2::ONE);
                assert!(
                    tile_item
                        .instance
                        .center
                        .abs_diff_eq(mapping.world_to_clip(tile_center), 1e-5)
                );
                let chunk = tile_item.tile_chunk.as_ref().unwrap();
                assert_eq!(chunk.view, view.id);
                assert!(
                    chunk.geometry[0]
                        .center
                        .abs_diff_eq(parent.transform_point2(outer_pose.xy() + Vec2::ONE), 1e-5)
                );
                Arc::clone(&chunk.geometry)
            })
            .collect::<Vec<_>>();
        assert!(Arc::ptr_eq(&chunks[0], &chunks[1]));
        Arc::clone(&chunks[0])
    };
    let first = update(&mut app, centers);
    let moved = Vec2::new(25.0, 15.0);
    app.world_mut()
        .unwrap()
        .entity_mut(cameras[0])
        .insert(Transform::from_xy(moved.x, moved.y));
    let second = update(&mut app, [moved, centers[1]]);
    assert!(Arc::ptr_eq(&first, &second));
}

#[test]
fn queue_and_hud_keep_the_policy_extracted_before_camera_mutation() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            Camera {
                target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                viewport: ViewportRect::new(0, 0, 100, 100),
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 100.,
                    zoom: 1.,
                    near: 0.1,
                    far: 1000.,
                },
                ..Camera::flat_2d()
            },
            Transform::from_xy(20., 0.),
        ))
        .id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::IDENTITY,
            ParallaxLayer2d {
                factor: Vec2::ONE,
                offset: Vec2::ZERO,
            },
        ))
        .id();
    app.add_systems(
        CoreStage::Extract,
        (move |world: &mut World| {
            let mut camera = world.get_mut::<Camera>(camera).unwrap();
            let config = camera.flat_mut().unwrap();
            config.parallax = !config.parallax;
        })
        .after(nara_scene::spatial::SpatialExtractSet::PublishViews),
    )
    .unwrap();
    for expected in [Vec2::X * 20., Vec2::ZERO] {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let view = &world.resource::<ExtractedViews>().as_slice()[0];
        let pose = (world.resource::<ViewEntityTransform2d>().0)(world, sprite, view).unwrap();
        assert_eq!(pose.translation, expected);
        let item = &world.resource::<QueuedSpriteItems>().as_slice()[0];
        assert!(
            item.instance
                .center
                .abs_diff_eq(view.mapping_2d().unwrap().world_to_clip(expected), 1e-5)
        );
        #[cfg(feature = "wgpu")]
        assert_eq!(
            world
                .resource::<super::super::scene::ExtractedScene2d>()
                .view(view)
                .disable_parallax,
            expected == Vec2::ZERO
        );
    }
}
