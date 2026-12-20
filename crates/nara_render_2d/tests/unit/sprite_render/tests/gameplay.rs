use std::f32::consts::FRAC_PI_2;

use crate::{
    Trail2d, Trail2dState,
    particles::{ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig, ParticlePlugin},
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
fn explicit_snapshot_and_same_key_queue_preserve_30k_sprite_order() {
    for with_view in [false, true] {
        let mut app = sprite_app();
        app.init_resource::<batching::ExtractSpritesWithoutViews>()
            .unwrap();
        let world = app.world_mut().unwrap();
        if with_view {
            world.spawn(offscreen_camera());
        }
        world
            .spawn_batch((0..30_000).map(|_| {
                (
                    Sprite::from_color(Vec2::ONE, Color::WHITE),
                    Transform2d::default(),
                )
            }))
            .for_each(drop);
        let mut runtime = start_runtime(app);
        runtime.drive(Duration::ZERO).unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        let world = runtime.world();
        let extracted = world.resource::<ExtractedSprites>();
        assert_eq!(extracted.len(), 30_000);
        assert!(
            extracted
                .as_slice()
                .windows(2)
                .all(|pair| pair[0].entity.index_u32() < pair[1].entity.index_u32())
        );
        let queued = world.resource::<QueuedSpriteItems>();
        let batches = world.resource::<SpriteBatches>();
        assert_eq!(batches.len(), usize::from(with_view));
        assert_eq!(queued.len(), if with_view { 30_000 } else { 0 });
        assert_eq!(batches.total_instances(), queued.len());
        for (index, item) in queued.as_slice().iter().enumerate() {
            assert_eq!(item.entity, extracted.as_slice()[index].entity);
            assert_eq!(item.source_order, index as u64);
        }
        assert!(extracted.snapshot.sprites_for_queue(false).is_empty());
        let snapshot = extracted.clone();
        assert!(std::ptr::eq(snapshot.as_slice(), extracted.as_slice()));
        let retained = batches.clone();
        let first = snapshot.as_slice()[0].entity;
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut sprite = world.get_mut::<Sprite>(first).unwrap();
                    sprite.material.tint = Color::BLACK;
                    sprite.sort_key = 1;
                })
            })
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        assert!(
            snapshot
                .as_slice()
                .iter()
                .all(|item| item.color == Color::WHITE)
        );
        let world = runtime.world();
        assert_eq!(
            world.resource::<ExtractedSprites>().as_slice()[0].color,
            Color::BLACK
        );
        let current = world.resource::<SpriteBatches>();
        if with_view {
            assert_eq!(retained.as_slice()[0].instances[0].color, Color::WHITE);
            assert_eq!(current.len(), 2);
            assert_eq!(current.as_slice()[1].instances[0].color, Color::BLACK);
            #[cfg(feature = "wgpu")]
            {
                assert_eq!(retained.owners.as_ref().unwrap()[0], first);
                assert_eq!(current.owners.as_ref().unwrap()[29_999], first);
            }
        } else {
            assert!(current.is_empty());
        }
        runtime.finish().unwrap();
    }
}

#[cfg(feature = "wgpu")]
#[test]
fn equal_length_pickable_toggle_preserves_retained_hits_and_order() {
    use crate::Pickable2d;
    use crate::sprite_render::presentation::{PresentedPick2d, PresentedTarget2d};
    use nara_render_core::{
        Extent2d, PresentedSpriteGeometry2d, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImagePacket, RenderImageTargets, SpritePickPosition2d,
    };

    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    let [a, b] = [0, 1].map(|sort_key| {
        let mut sprite = Sprite::from_color(Vec2::ONE, Color::WHITE);
        sprite.sort_key = sort_key;
        world
            .spawn((sprite, Transform2d::default(), Pickable2d))
            .id()
    });
    let mut runtime = start_runtime(app);
    runtime.drive(Duration::ZERO).unwrap();
    let views = runtime.world().resource::<ExtractedViews>();
    let view = views.as_slice()[0];
    let RenderTarget::Image(image) = view.target else {
        panic!("offscreen camera")
    };
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(image, Extent2d::new(140, 120).unwrap()).unwrap());
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        views,
    );
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    let hit = |world: &World, batches: &SpriteBatches| {
        let mut presented = PresentedTarget2d::capture(&frame.packets()[0]);
        presented
            .pick_list(view.id, RenderLayers::default())
            .unwrap()
            .geometry
            .extend(batches.picks.iter().cloned().map(PresentedPick2d::Quad));
        presented
            .pick(
                view.id,
                SpritePickPosition2d::Raster(Vec2::new(70.0, 60.0)),
                world.entities(),
            )
            .map(|hit| hit.entity)
    };
    let retained = runtime.world().resource::<SpriteBatches>().clone();
    assert_eq!(hit(runtime.world(), &retained), Some(b));

    // Detach the live owner stream from the snapshot, then reuse it on both toggles.
    runtime.drive(Duration::ZERO).unwrap();
    let owners = runtime
        .world()
        .resource::<SpriteBatches>()
        .owners
        .as_ref()
        .unwrap()
        .as_ptr();
    for enabled in [false, true] {
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    for entity in [a, b] {
                        if enabled {
                            world.entity_mut(entity).insert(Pickable2d);
                        } else {
                            world.entity_mut(entity).remove::<Pickable2d>();
                        }
                    }
                    if enabled {
                        world.get_mut::<Sprite>(a).unwrap().sort_key = 2;
                    }
                })
            })
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        let world = runtime.world();
        let current = world.resource::<SpriteBatches>();
        assert_eq!(world.resource::<QueuedSpriteItems>().len(), 2);
        let live = current.owners.as_deref().unwrap();
        assert_eq!(live.as_ptr(), owners);
        assert_eq!(live, if enabled { [b, a] } else { [a, b] });
        assert_eq!(current.picks.len(), if enabled { 2 } else { 0 });
        assert_eq!(hit(world, current), enabled.then_some(a));
        assert_eq!(retained.owners.as_deref().unwrap(), [a, b]);
        assert_eq!(retained.picks.len(), 2);
        assert_eq!(hit(world, &retained), Some(b));
    }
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
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Additive),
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
    assert_eq!(
        head.material.alpha_mode,
        AlphaMode::Blend(nara_asset::BlendMode::Additive)
    );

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
    let trail = world
        .spawn((
            ChildOf(layer),
            Trail2d {
                min_vertex_distance: 0.5,
                ..Default::default()
            },
        ))
        .id();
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

#[test]
fn authored_group_tracks_the_parent_foot_line_through_flips() {
    use nara_scene::components::SpriteSource;
    for (y, flip, actor_first) in [(2.5, false, true), (1.5, true, false)] {
        let mut app = sprite_app();
        let world = app.world_mut().unwrap();
        world.spawn(offscreen_camera());
        let make = |offset| {
            let mut sprite = Sprite::default();
            sprite.apply_source_layout(&SpriteSource {
                sort_group: Some(7),
                anchor: Some(Vec2::new(0.0, -0.5)),
                y_sort_offset: offset,
                flip_x: flip,
                flip_y: flip,
                ..Default::default()
            });
            sprite
        };
        let tree = world
            .spawn((make(Some(-3.0)), Transform2d::from_xy(0.0, 4.0)))
            .id();
        let actor = world
            .spawn((make(Some(-1.0)), Transform2d::from_xy(0.0, y)))
            .id();
        let weapon = world
            .spawn((make(None), Transform2d::from_xy(0.0, 3.0), ChildOf(actor)))
            .id();
        let mut runtime = start_runtime(app);
        runtime.drive(Duration::ZERO).unwrap();
        let queued = runtime.world().resource::<QueuedSpriteItems>();
        let order: Vec<_> = queued.as_slice().iter().map(|item| item.entity).collect();
        let expected = if actor_first {
            [actor, weapon, tree]
        } else {
            [tree, actor, weapon]
        };
        assert_eq!(order, expected);
        runtime.finish().unwrap();
    }
}
