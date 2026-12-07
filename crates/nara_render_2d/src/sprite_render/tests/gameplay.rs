use std::f32::consts::FRAC_PI_2;

use crate::{
    Pickable2d, RayPick2d, Trail2d, Trail2dState,
    lighting::{PointLight2d, SpotLight2d, Unlit2d, capture_view_lighting_2d},
    particles::{
        ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterState2d,
        ParticlePlugin,
    },
    pick_2d,
    sprite::SpriteAnchor,
    tilemap::TileRotation,
};

use super::*;

fn offscreen_camera() -> Camera2d {
    Camera2d {
        viewport: Some(ViewportRect::new(20, 10, 100, 100).unwrap()),
        ..Camera2d::default()
            .with_target(RenderTarget::Image(
                RenderImage2d::allocate_handle().unwrap(),
            ))
            .with_viewport_height(20.0)
    }
}

#[test]
fn bare_draw_components_spawn_with_a_complete_spatial_bundle() {
    let mut world = World::new();
    let camera = world.spawn(Camera2d::default()).id();
    let sprite = world
        .spawn(Sprite::from_color(Vec2::ONE, Color::WHITE))
        .id();
    let tilemap = world.spawn(Tilemap::default()).id();
    let trail = world.spawn(Trail2d::default()).id();
    let spot = world.spawn(SpotLight2d::default()).id();
    for entity in [camera, sprite, tilemap, trail, spot] {
        assert_eq!(
            world.get::<Transform2d>(entity),
            Some(&Transform2d::IDENTITY)
        );
        assert_eq!(
            world.get::<GlobalTransform2d>(entity),
            Some(&GlobalTransform2d::IDENTITY)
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
    let camera1 = world.spawn((camera.with_order(1), layer)).id();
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
    world.spawn((PointLight2d::default(), Transform2d::from_xy(0.0, 1.0)));
    world.spawn((
        PointLight2d::default(),
        Transform2d::from_xy(1.0, 0.0),
        layer,
    ));
    world.spawn((SpotLight2d::default(), layer));

    app.add_systems(
        CoreStage::Extract,
        (move |mut layers: nara_ecs::Query<&mut RenderLayers>| {
            // Downstream preparation uses the camera mask captured alongside the view.
            *layers.get_mut(camera1).unwrap() = RenderLayers::DEFAULT;
        })
        .after(RenderExtractSet::Views),
    )
    .unwrap();
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::from_millis(16)).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<Transform2d>(trail).unwrap().translation = Vec2::X;
                *world.get_mut::<RenderLayers>(camera1).unwrap() = layer;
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
        world.get::<RenderLayers>(camera1),
        Some(&RenderLayers::DEFAULT)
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
fn trail_ages_shared_joins_and_breaks_when_emission_restarts() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    let trail = Trail2d {
        min_vertex_distance: 1.0,
        lifetime: 1.0,
        width_start: 2.0,
        color_start: Color::rgb(0.0, 1.0, 0.0),
        color_end: Color::TRANSPARENT,
        alpha_mode: AlphaMode2d::Additive,
        layer: 3,
        ..Trail2d::default()
    };
    let entity = world.spawn(trail).id();
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let move_trail = |runtime: &mut RuntimeInstance, position, emitting| {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.get_mut::<Trail2d>(entity).unwrap().emitting = emitting;
                    world.get_mut::<Transform2d>(entity).unwrap().translation = position;
                })
            })
            .unwrap();
        runtime.drive(Duration::from_millis(125)).unwrap();
    };
    move_trail(&mut runtime, Vec2::new(0.25, 0.0), true);
    assert_eq!(
        runtime
            .world()
            .get::<Trail2dState>(entity)
            .unwrap()
            .point_count(),
        1
    );
    move_trail(&mut runtime, Vec2::new(2.0, 0.0), true);
    move_trail(&mut runtime, Vec2::new(2.0, 2.0), true);
    let extracted = runtime.world().resource::<ExtractedSprites>();
    let [tail, head] = extracted.as_slice() else {
        panic!("two connected segments")
    };
    let join = tail.trail.unwrap()[1];
    assert_eq!(join.center, head.world_center);
    assert_eq!(
        join.place(Vec2::ZERO),
        head.trail.unwrap()[0].place(Vec2::ZERO)
    );
    assert_eq!(join.color, head.color);
    assert_eq!(tail.world_center, Vec2::ZERO);
    assert_eq!(tail.color.a, 0.625);
    assert_eq!(head.trail.unwrap()[1].color, Color::rgb(0.0, 1.0, 0.0));
    assert_eq!(head.layer, 3);
    assert_eq!(head.material.alpha_mode, AlphaMode2d::Additive);

    move_trail(&mut runtime, Vec2::new(4.0, 3.0), false);
    move_trail(&mut runtime, Vec2::new(6.0, 5.0), true);
    assert_eq!(runtime.world().resource::<ExtractedSprites>().len(), 2);
    move_trail(&mut runtime, Vec2::new(8.0, 5.0), true);
    assert_eq!(runtime.world().resource::<ExtractedSprites>().len(), 3);
    for _ in 0..4 {
        runtime.drive(Duration::from_millis(250)).unwrap();
    }
    assert!(runtime.world().resource::<ExtractedSprites>().is_empty());
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut trail = world.get_mut::<Trail2dState>(entity).unwrap();
                trail.clear();
                assert_eq!(trail.point_count(), 0);
            })
        })
        .unwrap();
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
                    item.get_mut::<Transform2d>().unwrap().translation = position;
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
    let camera1 = world.spawn((camera.with_order(1), layer1)).id();
    let quad = Sprite::from_color(Vec2::splat(4.0), Color::WHITE);
    let default = world.spawn((quad.clone(), Pickable2d)).id();
    let hidden_parent = world
        .spawn((Transform2d::IDENTITY, Visibility::Hidden))
        .id();
    world.spawn((
        quad.clone().with_layer(99),
        Pickable2d,
        ChildOf(hidden_parent),
    ));
    world.spawn(quad.clone().with_layer(99));
    let broad = world
        .spawn((quad.clone().with_layer(3), Pickable2d, layer1))
        .id();
    let mut anchored = Sprite::from_color(Vec2::new(4.0, 2.0), Color::WHITE).with_layer(1);
    anchored.anchor = SpriteAnchor {
        normalized: Vec2::new(0.5, -0.5),
    };
    let transform = Transform2d::from_xy(1.0, 1.0)
        .with_rotation(FRAC_PI_2)
        .with_z(2.5);
    let top = world.spawn((anchored, transform, Pickable2d, layer1)).id();
    world.spawn((
        quad.with_layer(999),
        Pickable2d,
        layer1,
        Transform2d::from_scale(Vec2::ZERO),
    ));

    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let world = runtime.world();
    let point = transform.transform_point(Vec2::new(-1.0, 1.0));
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
        let hit = RayPick2d::pick_pointer(world, view, screen).unwrap();
        assert_eq!(hit.entity, expected);
        assert!(hit.camera == camera0 || hit.camera == camera1);
        assert_eq!(hit.view, view.id);
        assert!(hit.world_position.abs_diff_eq(point, 1e-5));
        assert!(RayPick2d::pick_pointer(world, view, Vec2::new(120.0, 60.0)).is_none());
    }
    assert_eq!(pick_2d(world, point, RenderLayers::NONE), None);
    runtime.finish().unwrap();
}

#[test]
fn tile_centers_round_trip_and_cell_flags_reorient_atlas_uvs_in_place() {
    let mut tilemap = Tilemap::new(Vec2::new(4.0, 2.0));
    let coord = TileCoord::new(-2, 3);
    let transform = Transform2d::from_xy(9.0, 11.0)
        .with_rotation(FRAC_PI_2)
        .with_scale(Vec2::new(-2.0, 3.0));
    let global = GlobalTransform2d::from_transform(transform);
    let pos = tilemap.tile_to_world(coord, &global).unwrap();
    assert_eq!(tilemap.world_to_tile(pos, &global), Some(coord));
    assert_eq!(
        tilemap.world_to_tile(Vec2::new(-0.25, -2.0), &GlobalTransform2d::IDENTITY),
        Some(TileCoord::new(-1, -1))
    );
    assert!(
        tilemap
            .world_to_tile(Vec2::splat(f32::MAX), &global)
            .is_none()
    );
    assert!(
        tilemap
            .world_to_tile(
                Vec2::ONE,
                &GlobalTransform2d::from_transform(Transform2d::from_scale(Vec2::ZERO))
            )
            .is_none()
    );

    let mut app = sprite_app();
    let tileset = nara_asset::allocate_anonymous_handle().unwrap();
    let image = nara_asset::allocate_anonymous_handle().unwrap();
    insert_loaded_image(&mut app, image);
    let mut tilesets = Assets::<TileSet>::default();
    tilesets.insert(
        tileset,
        TileSet::from_image(image, TileAtlasLayout::grid(tilemap.tile_size, 2, 2)),
    );
    app.insert_resource(tilesets).unwrap();
    let mut camera = offscreen_camera();
    camera.viewport_height = 100.0;
    let world = app.world_mut().unwrap();
    world.spawn(camera);
    let cell = TileCell::new(TileIndex::new(1));
    tilemap.set_cell(coord, cell);
    let entity = world.spawn((tilemap.with_tileset(tileset), transform)).id();
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let original = runtime.world().resource::<ExtractedSprites>().as_slice()[0].clone();
    let revision = runtime
        .world()
        .get::<Tilemap>(entity)
        .unwrap()
        .chunk_revisions()
        .next()
        .unwrap();

    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<Tilemap>(entity).unwrap().set_cell(
                    coord,
                    cell.with_flip(true, false)
                        .with_rotation(TileRotation::Ccw90),
                );
            })
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let changed = &runtime.world().resource::<ExtractedSprites>().as_slice()[0];
    assert_eq!(changed.world_center, pos);
    assert_eq!(
        (changed.world_x_axis, changed.world_y_axis),
        (original.world_y_axis, -original.world_x_axis)
    );
    assert_eq!(
        changed.texture_region,
        TextureUvRect::new(Vec2::new(1.0, 0.0), Vec2::new(-0.5, 0.5))
    );
    let batches = runtime.world().resource::<SpriteBatches>();
    let chunk = batches.as_slice()[0].tile_chunk.as_ref().unwrap();
    assert!(chunk.change.revision > revision.revision);
    assert_eq!(chunk.geometry[0].x_axis, changed.world_x_axis);
    runtime.finish().unwrap();
}

#[test]
fn queue_keeps_world_particles_and_both_trail_samples_at_their_parallax_anchors() {
    use crate::camera::ParallaxLayer2d;

    let mut app = sprite_app();
    app.add_plugin(ParticlePlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    let parent = world.spawn(Transform2d::IDENTITY).id();
    let layer = world
        .spawn((
            ChildOf(parent),
            ParallaxLayer2d {
                offset: Vec2::X,
                factor: Vec2::splat(0.5),
            },
        ))
        .id();
    let [world_particle, local_particle] = [false, true].map(|local_space| {
        world
            .spawn((
                ChildOf(layer),
                ParticleEmitter2d::new(ParticleEmitterConfig {
                    burst: 1,
                    clock: ParticleClock2d::Virtual,
                    local_space,
                    ..Default::default()
                })
                .unwrap(),
            ))
            .id()
    });
    let trail = world.spawn((ChildOf(layer), Trail2d::default())).id();
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::from_millis(16)).unwrap();
    runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<Transform2d>(parent).unwrap().translation = Vec2::new(3.0, 0.0);
            })
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    let world = runtime.world();
    let mapping = world.resource::<ExtractedViews>().as_slice()[0]
        .mapping_2d()
        .unwrap();
    let queued = world.resource::<QueuedSpriteItems>();
    let instance = |entity| {
        queued
            .as_slice()
            .iter()
            .find(|item| item.entity == entity)
            .unwrap()
            .instance
    };
    let first = mapping.world_to_clip(Vec2::X);
    let second = mapping.world_to_clip(Vec2::new(4.0, 0.0));
    assert!(instance(world_particle).center.abs_diff_eq(first, 1e-5));
    assert!(instance(local_particle).center.abs_diff_eq(second, 1e-5));
    let segment = instance(trail);
    assert!(segment.center.abs_diff_eq(first, 1e-5));
    assert!(segment.trail_end.unwrap().center.abs_diff_eq(second, 1e-5));
    runtime.finish().unwrap();
}
