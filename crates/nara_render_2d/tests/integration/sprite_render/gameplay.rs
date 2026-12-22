use std::f32::consts::FRAC_PI_2;

use nara_picking::RayPickQuery2d;
use nara_picking::pick_2d;
use nara_render_2d::{
    Pickable2d, Trail2d, Trail2dState,
    lighting::{PointLight2d, SpotLight2d, Unlit2d, capture_view_lighting_2d},
    particles::{
        ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterState2d,
        ParticlePlugin,
    },
    sprite::SpriteAnchor,
};

use super::*;

#[test]
fn nested_parallax_picks_follow_each_view_and_the_latest_scene() {
    use nara_render_2d::camera::ParallaxLayer2d;

    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    for center in [10.0, -20.0] {
        world.spawn((
            Camera {
                target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                viewport: ViewportRect::new(0, 0, 100, 100),
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: 100.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                },
                ..Default::default()
            },
            Transform::from_xy(center, 0.0),
        ));
    }
    let outer = world
        .spawn((
            ParallaxLayer2d {
                offset: Vec2::X * 3.0,
                factor: Vec2::splat(0.5),
            },
            Transform::from_xy(100.0, 200.0),
        ))
        .id();
    let inner = world
        .spawn((
            ParallaxLayer2d {
                offset: Vec2::NEG_X,
                factor: Vec2::splat(0.25),
            },
            ChildOf(outer),
        ))
        .id();
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            Transform::from_xy(1.0, 0.0),
            ChildOf(inner),
            Pickable2d,
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let hits = app
        .world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .map(|&view| {
            let center = view.mapping_2d().unwrap().clip_to_world(Vec2::ZERO);
            let point = view
                .world_to_viewport(Vec2::X * 3.0 + 0.75 * center)
                .unwrap();
            assert_eq!(
                RayPickQuery2d::pick_pointer(app.world(), &view, point)
                    .unwrap()
                    .entity,
                sprite
            );
            assert!(
                RayPickQuery2d::pick_pointer(app.world(), &view, point + Vec2::X * 10.0).is_none()
            );
            (view, point)
        })
        .collect::<Vec<_>>();
    assert_eq!(hits.len(), 2);
    app.world_mut()
        .unwrap()
        .get_mut::<ParallaxLayer2d>(inner)
        .unwrap()
        .offset
        .x += 5.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    for (view, point) in hits {
        assert!(RayPickQuery2d::pick_pointer(app.world(), &view, point).is_none());
    }
}

fn offscreen_camera() -> Camera {
    Camera {
        viewport: Some(ViewportRect::new(20, 10, 100, 100).unwrap()),
        ..Camera::default()
            .with_target(RenderTarget::Image(
                RenderImage2d::allocate_handle().unwrap(),
            ))
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 20.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap()
    }
}

#[test]
fn bare_draw_components_spawn_with_a_complete_spatial_bundle() {
    let mut world = World::new();
    let camera = world.spawn(Camera::default()).id();
    let sprite = world
        .spawn(Sprite::from_color(Vec2::ONE, Color::WHITE))
        .id();
    let tilemap = world.spawn(Tilemap::default()).id();
    let trail = world.spawn(Trail2d::default()).id();
    let spot = world.spawn(SpotLight2d::default()).id();
    for entity in [camera, sprite, tilemap, trail, spot] {
        assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
        assert_eq!(
            world.get::<GlobalTransform>(entity),
            Some(&GlobalTransform::IDENTITY)
        );
    }
}

#[test]
fn views_isolate_sprites_tiles_particles_trails_and_lights_by_render_layer() {
    let mut app = sprite_app();
    app.add_plugin(ParticlePlugin).unwrap();
    let image = nara_asset::allocate_anonymous_handle().unwrap();
    insert_loaded_image(&mut app, image);
    let world = app.world_mut().unwrap();
    let camera = offscreen_camera();
    let layer = RenderLayers::layer(1);
    let camera0 = world.spawn(camera).id();
    let camera1 = world
        .spawn(camera.with_order(1).with_render_layers(layer))
        .id();
    let sprite0 = world
        .spawn(Sprite::from_color(Vec2::ONE, Color::WHITE))
        .id();
    let sprite1 = world
        .spawn((Sprite::from_color(Vec2::ONE, Color::WHITE), layer, Unlit2d))
        .id();
    let mut map = Tilemap::new(Vec2::ONE);
    map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    let tile0 = world.spawn(map.clone()).id();
    let tile1 = world.spawn((map, layer)).id();
    let region = TextureRegion::new(Vec2::splat(0.25), Vec2::splat(0.5));
    let config = ParticleEmitterConfig {
        burst: 1,
        texture_region: Some(region),
        clock: ParticleClock2d::Virtual,
        ..Default::default()
    };
    let particles0 = world
        .spawn(ParticleEmitter2d::new(config.clone()).unwrap())
        .id();
    let particles1 = world
        .spawn((ParticleEmitter2d::new(config).unwrap(), layer))
        .id();
    for entity in [particles0, particles1] {
        world
            .get_mut::<ParticleEmitterState2d>(entity)
            .unwrap()
            .set_texture(Some(image));
    }
    let trail = world.spawn((Trail2d::default(), layer)).id();
    world.spawn((PointLight2d::default(), Transform::from_xy(0.0, 1.0)));
    world.spawn((PointLight2d::default(), Transform::from_xy(1.0, 0.0), layer));
    world.spawn((SpotLight2d::default(), layer));

    app.add_systems(
        CoreStage::Extract,
        (move |mut cameras: nara_ecs::Query<&mut Camera>| {
            // Downstream preparation uses the camera mask captured alongside the view.
            cameras.get_mut(camera1).unwrap().render_layers = RenderLayers::DEFAULT;
        })
        .after(RenderExtractSet::Views),
    )
    .unwrap();
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::from_millis(16)).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .get_mut::<Transform>(trail)
                    .unwrap()
                    .set_xy(Vec2::X * 5.0);
                world.get_mut::<Camera>(camera1).unwrap().render_layers = layer;
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    let world = runtime.world();
    let views = world.resource::<ExtractedViews>();
    let [view0, view1] = views.as_slice() else {
        panic!("two views")
    };
    assert_eq!(
        (view0.camera_entity, view1.camera_entity),
        (camera0, camera1)
    );
    assert_eq!(
        world.get::<Camera>(camera1).unwrap().render_layers,
        RenderLayers::DEFAULT
    );
    let queued = world.resource::<QueuedSpriteItems>();
    for (index, expected) in [
        vec![sprite0, tile0, particles0],
        vec![sprite1, tile1, particles1, trail],
    ]
    .into_iter()
    .enumerate()
    {
        let draws: Vec<_> = queued
            .as_slice()
            .iter()
            .filter(|draw| draw.view_index == index)
            .collect();
        assert_eq!(draws.len(), expected.len());
        for entity in expected {
            assert!(draws.iter().any(|draw| draw.entity == entity));
        }
    }
    let atlas_draw = queued
        .as_slice()
        .iter()
        .find(|draw| draw.entity == particles1)
        .unwrap();
    assert_eq!(
        atlas_draw.instance.uv,
        TextureUvRect::from_texture_region(region)
    );
    assert!(
        queued
            .as_slice()
            .iter()
            .find(|draw| draw.entity == sprite1)
            .unwrap()
            .unlit
    );
    let batches = world.resource::<SpriteBatches>();
    assert_eq!(batches.for_view(0).filter(|batch| batch.unlit).count(), 0);
    assert_eq!(batches.for_view(1).filter(|batch| batch.unlit).count(), 1);

    let lights0 = capture_view_lighting_2d(world, view0).unwrap();
    assert_eq!(lights0.point_lights().len(), 1);
    assert_eq!(lights0.point_lights()[0].position, Vec2::Y);
    assert!(lights0.spot_lights().is_empty());
    let lights1 = capture_view_lighting_2d(world, view1).unwrap();
    assert_eq!(lights1.point_lights().len(), 1);
    assert_eq!(lights1.point_lights()[0].position, Vec2::X);
    assert_eq!(lights1.spot_lights().len(), 1);
    runtime.finish().unwrap();
}

#[test]
fn reattaching_a_trail_before_extract_starts_a_new_path_at_the_teleport_destination() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    let trail = Trail2d {
        lifetime: 10.0,
        min_vertex_distance: 0.1,
        ..Default::default()
    };
    let entity = world.spawn(trail.clone()).id();
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let move_trail = |runtime: &mut RuntimeInstance, position: Vec2, reattach: bool| {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut item = world.entity_mut(entity);
                    if reattach {
                        item.remove::<Trail2d>();
                    }
                    item.get_mut::<Transform>().unwrap().set_xy(position);
                    if reattach {
                        item.insert(trail.clone());
                    }
                })
            })
            .unwrap();
        runtime.drive(Duration::from_millis(16)).unwrap();
    };
    move_trail(&mut runtime, Vec2::X, false);
    assert_eq!(
        runtime
            .world()
            .get::<Trail2dState>(entity)
            .unwrap()
            .point_count(),
        2
    );
    move_trail(&mut runtime, Vec2::new(5.0, 5.0), true);
    assert_eq!(
        runtime
            .world()
            .get::<Trail2dState>(entity)
            .unwrap()
            .point_count(),
        1
    );
    assert!(runtime.world().resource::<ExtractedSprites>().is_empty());
    move_trail(&mut runtime, Vec2::new(6.0, 5.0), false);
    let sprites = runtime.world().resource::<ExtractedSprites>();
    assert_eq!(sprites.as_slice()[0].world_center, Vec2::new(5.0, 5.0));
    runtime.finish().unwrap();
}

#[test]
fn picking_uses_anchored_transformed_quads_layers_and_painter_order() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    let camera = offscreen_camera();
    let layer1 = RenderLayers::layer(1);
    let camera0 = world.spawn(camera).id();
    let camera1 = world
        .spawn(camera.with_order(1).with_render_layers(layer1))
        .id();
    let quad = Sprite::from_color(Vec2::splat(4.0), Color::WHITE);
    let default = world.spawn((quad.clone(), Pickable2d)).id();
    let hidden_parent = world.spawn((Transform::IDENTITY, Visibility::Hidden)).id();
    world.spawn((
        quad.clone().with_layer(99),
        Pickable2d,
        ChildOf(hidden_parent),
    ));
    world.spawn(quad.clone().with_layer(99));
    let broad = world
        .spawn((quad.clone().with_layer(3), Pickable2d, layer1))
        .id();
    // The higher painter layer wins the overlap even at a lower world Z.
    let mut anchored = Sprite::from_color(Vec2::new(4.0, 2.0), Color::WHITE).with_layer(4);
    anchored.anchor = SpriteAnchor {
        normalized: Vec2::new(0.5, -0.5),
    };
    let transform = Transform::from_xy(1.0, 1.0).with_rotation_z(FRAC_PI_2);
    let top = world
        .spawn((
            anchored,
            transform,
            Pickable2d,
            layer1,
            nara_scene::spatial::RenderOrder2d {
                sub_order: -2.5,
                ..Default::default()
            },
        ))
        .id();
    world.spawn((
        quad.with_layer(999),
        Pickable2d,
        layer1,
        Transform::from_scale(nara_core::Vec3::Z),
    ));

    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let world = runtime.world();
    let point =
        super::projected(GlobalTransform::from(transform)).transform_point2(Vec2::new(-1.0, 1.0));
    assert_eq!(pick_2d(world, point, RenderLayers::DEFAULT), Some(default));
    assert_eq!(pick_2d(world, point, layer1), Some(top));
    assert_eq!(pick_2d(world, Vec2::new(1.0, 1.6), layer1), Some(broad));
    for view in world.resource::<ExtractedViews>().as_slice() {
        let expected = if view.camera_entity == camera1 {
            top
        } else {
            default
        };
        let screen = view.world_to_viewport(point).unwrap();
        let hit = RayPickQuery2d::pick_pointer(world, view, screen).unwrap();
        assert_eq!(hit.entity, expected);
        assert!(hit.camera == camera0 || hit.camera == camera1);
        assert_eq!(hit.view, view.id);
        assert!(hit.world_position.abs_diff_eq(point, 1e-5));
        assert!(RayPickQuery2d::pick_pointer(world, view, Vec2::new(120.0, 60.0)).is_none());
    }
    assert_eq!(pick_2d(world, point, RenderLayers::NONE), None);
    runtime.finish().unwrap();
}
