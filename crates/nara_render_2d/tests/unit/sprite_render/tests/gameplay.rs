use std::f32::consts::FRAC_PI_2;

use crate::{
    Trail2d, Trail2dState,
    particles::{ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig, ParticlePlugin},
    tilemap::TileRotation,
};

use super::*;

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
fn optional_order_crosses_custom_disabled_relays_without_drawing_disabled_leaves() {
    use nara_ecs::Component;
    use nara_scene::spatial::{RenderOrder2d, effective_sub_order_2d};

    #[derive(Component)]
    struct Hidden;

    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<Hidden>();
    world.spawn(offscreen_camera());
    let root = world
        .spawn(RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        })
        .id();
    let relay = world.spawn((ChildOf(root), Hidden, Sprite::default())).id();
    let optional = world.spawn((ChildOf(relay), Sprite::default())).id();
    let explicit = world
        .spawn((ChildOf(relay), Sprite::default(), RenderOrder2d::default()))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let quads = world.resource::<ExtractedSprites>();
    assert_eq!(quads.len(), 2);
    for entity in [optional, explicit] {
        let quad = quads
            .as_slice()
            .iter()
            .find(|quad| quad.entity == entity)
            .unwrap();
        assert_eq!(quad.world_z, 1.25);
        assert_eq!(quad.world_z, effective_sub_order_2d(world, entity));
    }
}

#[test]
fn inherit_sort_uses_rank_deficient_parent_metadata_and_child_depth() {
    use nara_core::Quat;
    use nara_scene::spatial::RenderOrder2d;

    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    let sideways = Quat::from_xyzw(0.5, 0.5, 0.5, 0.5);
    let parent = world
        .spawn((
            Sprite::default(),
            RenderOrder2d {
                layer: 3,
                sort_group: Some(8),
                sub_order: 1.25,
                y_sort_offset: Some(5.0),
            },
            Transform::from_xy(0.0, 3.0).with_rotation(sideways),
        ))
        .id();
    let child = world
        .spawn((
            ChildOf(parent),
            Sprite {
                inherit_sort: true,
                ..Sprite::default()
            },
            RenderOrder2d {
                sub_order: 0.75,
                ..Default::default()
            },
            Transform::from_rotation(sideways.inverse()),
        ))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    let [quad] = app.world().resource::<ExtractedSprites>().as_slice() else {
        panic!("only the full-rank child is drawable")
    };
    assert_eq!(quad.entity, child);
    assert_eq!(
        (quad.layer, quad.world_z, quad.sort_key, quad.world_sort_y),
        (3, 2.0, 8, 3.0)
    );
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
                    Transform::default(),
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
                assert!(retained.painter_orders.is_empty());
                assert!(current.painter_orders.is_empty());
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
        world.spawn((sprite, Transform::default(), Pickable2d)).id()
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
            .pick_list(view.id)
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
                    world.get_mut::<Transform>(entity).unwrap().set_xy(position);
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
        join.place(Some(Vec2::ZERO)),
        head.trail.unwrap()[0].place(Some(Vec2::ZERO))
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
    let transform = Transform::from_xy(9.0, 11.0)
        .with_rotation_z(FRAC_PI_2)
        .with_scale(Vec2::new(-2.0, 3.0).extend(1.0));
    let global = GlobalTransform::from_transform(transform);
    let pos = tilemap.tile_to_world(coord, &global).unwrap();
    assert_eq!(tilemap.world_to_tile(pos, &global), Some(coord));
    assert_eq!(
        tilemap.world_to_tile(Vec2::new(-0.25, -2.0), &GlobalTransform::IDENTITY),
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
                &GlobalTransform::from_transform(Transform::from_scale(nara_core::Vec3::Z))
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
    camera.projection = nara_render_data::CameraProjection::Orthographic {
        height: 100.0,
        zoom: 1.0,
        near: 0.1,
        far: 1000.0,
    };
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
    let parent = world.spawn(Transform::IDENTITY).id();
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
                world
                    .get_mut::<Transform>(parent)
                    .unwrap()
                    .set_xy(Vec2::new(3.0, 0.0));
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

    runtime
        .apply_command(move |world: &mut World| {
            world.get_mut::<Transform>(parent).unwrap().scale.y = 0.0;
            world
                .get_mut::<crate::particles::ParticleEmitterState2d>(world_particle)
                .unwrap()
                .burst(1);
        })
        .unwrap();
    runtime.drive(Duration::from_millis(16)).unwrap();
    let queued = runtime.world().resource::<QueuedSpriteItems>().as_slice();
    assert!(!queued.iter().any(|quad| quad.entity == local_particle));
    let particles: Vec<_> = queued
        .iter()
        .filter(|quad| quad.entity == world_particle)
        .collect();
    let [particle] = particles.as_slice() else {
        panic!("only the pre-existing birth remains")
    };
    assert!(particle.instance.center.abs_diff_eq(first, 1e-5));
    assert!(particle.instance.y_axis.length() > 0.0);
    let trail = &queued
        .iter()
        .find(|quad| quad.entity == trail)
        .unwrap()
        .instance;
    assert!(trail.center.abs_diff_eq(first, 1e-5));
    assert!(trail.trail_end.unwrap().center.abs_diff_eq(second, 1e-5));
    runtime.finish().unwrap();
}

#[test]
fn a_rounded_zero_entity_displacement_still_rebases_particle_and_trail_anchors() {
    use crate::camera::ParallaxLayer2d;
    use crate::particles::ParticleEmitterState2d;
    use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d};

    let mut app = sprite_app();
    app.add_plugin(ParticlePlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(FloatingOriginSettings3d {
        rebase_threshold: 0.5,
        ..Default::default()
    });
    world.spawn((offscreen_camera(), Transform::from_xy(1.0, 0.0)));
    let large = 2_f32.powi(26);
    let emitter = world
        .spawn((
            Transform::from_xy(large, 0.0),
            ParallaxLayer2d {
                offset: Vec2::ZERO,
                factor: Vec2::X * 0.5,
            },
            ParticleEmitter2d::new(ParticleEmitterConfig {
                burst: 1,
                clock: ParticleClock2d::Virtual,
                ..Default::default()
            })
            .unwrap(),
            Trail2d {
                min_vertex_distance: 0.125,
                ..Default::default()
            },
        ))
        .id();
    let frame = Duration::from_millis(16);
    app.update_with_delta(frame).unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<ParallaxLayer2d>(emitter).unwrap().offset.y = 1.0;
    app.update_with_delta(frame).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_xy(1.0, 0.0)));
    world.get_mut::<ParallaxLayer2d>(emitter).unwrap().offset.y = 2.0;
    world
        .get_mut::<ParticleEmitterState2d>(emitter)
        .unwrap()
        .burst(1);
    app.update_with_delta(frame).unwrap();

    let world = app.world();
    assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 1);
    assert_eq!(
        world
            .get::<GlobalTransform>(emitter)
            .unwrap()
            .translation()
            .x,
        large
    );
    let mapping = world.resource::<ExtractedViews>().as_slice()[0]
        .mapping_2d()
        .unwrap();
    let queued = world.resource::<QueuedSpriteItems>().as_slice();
    assert_eq!(queued.len(), 4);
    for quad in queued {
        let center = mapping.clip_to_world(quad.instance.center);
        assert!((center.x + 0.5).abs() < 1e-5, "{center:?}");
        if let Some(end) = quad.instance.trail_end {
            assert!((mapping.clip_to_world(end.center).x + 0.5).abs() < 1e-5);
        }
    }
}

#[test]
fn reflected_text_and_cpu_particles_capture_surface_normal_handedness() {
    use crate::Text2d;
    use nara_asset::allocate_anonymous_handle;
    use nara_render_data::LightSurface2d;

    let mut app = sprite_app();
    app.add_plugin(ParticlePlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    let surface = LightSurface2d {
        normal_map: Some(allocate_anonymous_handle::<ImageAsset>().unwrap().into()),
        ..Default::default()
    };
    let reflected = Transform::from_scale(Vec2::new(-2.0, 1.0).extend(1.0));
    let text = world
        .spawn((Text2d::new("A"), surface.clone(), reflected))
        .id();
    let emitter = world
        .spawn((
            ParticleEmitter2d::new(ParticleEmitterConfig {
                burst: 1,
                clock: ParticleClock2d::Virtual,
                ..Default::default()
            })
            .unwrap(),
            surface,
            reflected,
        ))
        .id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let quads = app.world().resource::<ExtractedSprites>().as_slice();
    assert_eq!(quads.len(), 2);
    for entity in [text, emitter] {
        let quad = quads.iter().find(|quad| quad.entity == entity).unwrap();
        assert_eq!(quad.normal, [-1.0, 0.0, -1.0, 1.0]);
    }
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
            .spawn((make(Some(-3.0)), Transform::from_xy(0.0, 4.0)))
            .id();
        let actor = world
            .spawn((make(Some(-1.0)), Transform::from_xy(0.0, y)))
            .id();
        let weapon = world
            .spawn((make(None), Transform::from_xy(0.0, 3.0), ChildOf(actor)))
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

#[test]
fn nine_slice_retains_uvs_for_separately_bound_surface_normals() {
    use crate::sprite::{NineSlice, SpriteScaleMode};
    use nara_asset::allocate_anonymous_handle;
    use nara_render_data::LightSurface2d;
    let mut app = sprite_app();
    let image = allocate_anonymous_handle().unwrap();
    insert_loaded_image(&mut app, image);
    let world = app.world_mut().unwrap();
    world.spawn(offscreen_camera());
    world.spawn((
        Sprite::from_image(image, Vec2::splat(16.))
            .with_scale_mode(SpriteScaleMode::Sliced(NineSlice::new(0.5, 0.5, 0.5, 0.5))),
        LightSurface2d {
            normal_map: Some(allocate_anonymous_handle::<ImageAsset>().unwrap().into()),
            ..Default::default()
        },
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let quads = app.world().resource::<ExtractedSprites>().as_slice();
    assert_eq!(quads.len(), 9);
    for quad in quads {
        assert!(quad.normal_map.is_none());
        let slice = quad.slice_uv.expect("missing surface UV mapping");
        assert_eq!(slice.uv, TextureUvRect::FULL);
        #[cfg(feature = "wgpu")]
        assert_eq!(slice.region(ImageExtent::new(2, 2)), quad.texture_region);
    }
}
