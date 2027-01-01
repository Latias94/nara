use super::*;
use nara_core::Mat3;
use nara_ecs::bevy_ecs::system::RunSystemOnce;

#[test]
fn no_view_queue_preserves_validation_and_missing_texture_counts() {
    let mut missing = placeholder_extracted_sprite();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    missing.material.texture = Some(nara_asset::TextureRef::handle(handle));
    let mut invalid = missing.clone();
    invalid.texture_region.min.x = f32::NAN;
    let sprites = [placeholder_extracted_sprite(), missing, invalid];
    let (queued, stats) = run_queue(&sprites, &[]);
    assert!(queued.is_empty());
    assert_eq!(stats.invalid_texture_regions, 1);
    assert_eq!(stats.unprepared_textures, 1);
    let (_, visible) = run_queue(&sprites, &[clip_view()]);
    assert_eq!(
        visible.invalid_texture_regions,
        stats.invalid_texture_regions
    );
    assert_eq!(visible.unprepared_textures, stats.unprepared_textures);
}

#[test]
fn clip_bounds_keep_touching_affine_and_uncertain_quads() {
    let half_x = Vec2::new(0.5, 0.0);
    let half_y = Vec2::new(0.0, 0.5);
    let cases = [
        (Vec2::new(1.5, 0.0), half_x, half_y, true),
        (Vec2::new(-1.5, 0.0), half_x, half_y, true),
        (Vec2::new(0.0, 1.5), half_x, half_y, true),
        (Vec2::new(0.0, -1.5), half_x, half_y, true),
        (Vec2::new(1.51, 0.0), half_x, half_y, false),
        (Vec2::new(-1.51, 0.0), half_x, half_y, false),
        (Vec2::new(0.0, 1.51), half_x, half_y, false),
        (Vec2::new(0.0, -1.51), half_x, half_y, false),
        (
            Vec2::new(1.2, 0.0),
            Vec2::new(-0.4, 0.3),
            Vec2::new(0.3, 0.4),
            true,
        ),
        (
            Vec2::new(1.2, 0.0),
            Vec2::new(-0.5, 0.2),
            Vec2::new(0.7, 0.4),
            true,
        ),
        (Vec2::ZERO, Vec2::ZERO, Vec2::ZERO, true),
        (Vec2::splat(5.0), Vec2::ZERO, Vec2::ZERO, false),
        (Vec2::new(f32::NAN, 5.0), half_x, half_y, false),
        (Vec2::new(f32::INFINITY, 5.0), half_x, half_y, false),
        (
            Vec2::new(f32::MAX, 5.0),
            Vec2::new(f32::MAX, 0.0),
            half_y,
            true,
        ),
    ];
    for (index, (center, x_axis, y_axis, retained)) in cases.into_iter().enumerate() {
        let sprite = extracted(index as u32, center, x_axis, y_axis);
        let (queued, _) = run_queue(&[sprite], &[clip_view()]);
        assert_eq!(
            !queued.is_empty(),
            retained,
            "case {index}: {center:?}, {x_axis:?}, {y_axis:?}"
        );
    }
}

#[test]
fn clip_culling_retains_f32_vertex_cancellation_inside_an_exactly_offscreen_bound() {
    let sprite = extracted(
        0,
        Vec2::new(67_108_864.0, 0.0),
        Vec2::new(6.0, 0.5),
        Vec2::new(67_108_856.0, 0.0),
    );
    let projected = crate::sprite_render::queue::project_sprite(
        clip_view().mapping_2d().unwrap(),
        &sprite,
        None,
        true,
    );
    let exact_left = f64::from(projected.center.x)
        - f64::from(projected.x_axis.x).abs()
        - f64::from(projected.y_axis.x).abs();
    assert_eq!(exact_left, 2.0);
    // Match the stock vertex shader's f32 additions, rather than reassociating its geometry.
    let vertex = (projected.center - projected.x_axis) - projected.y_axis;
    assert_eq!(vertex, Vec2::new(0.0, -0.5));
    let (queued, _) = run_queue(&[sprite], &[clip_view()]);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].instance, projected);
}

#[test]
fn affine_camera_and_offset_viewport_cull_the_projected_quad() {
    let viewport = ViewportRect::new(17, 29, 320, 180).unwrap();
    let mapping = ViewMapping2d::orthographic(
        Mat3::from_translation(Vec2::new(10.0, -5.0))
            * Mat3::from_scale(Vec2::new(-2.0, 0.5))
            * Mat3::from_angle(0.7),
        180.0,
        viewport,
    )
    .unwrap();
    let view = ExtractedView {
        viewport,
        mapping: mapping.into(),
        ..clip_view()
    };
    let origin = mapping.clip_to_world(Vec2::ZERO);
    let world_x = mapping.clip_to_world(Vec2::new(0.3, 0.2)) - origin;
    let world_y = mapping.clip_to_world(Vec2::new(-0.2, 0.4)) - origin;
    let sprites = [
        extracted(
            0,
            mapping.clip_to_world(Vec2::new(0.9, 0.1)),
            world_x,
            world_y,
        ),
        extracted(
            1,
            mapping.clip_to_world(Vec2::new(3.0, 0.1)),
            world_x,
            world_y,
        ),
    ];
    let (queued, _) = run_queue(&sprites, &[view]);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].entity, sprites[0].entity);
    assert!(
        queued[0]
            .instance
            .center
            .abs_diff_eq(Vec2::new(0.9, 0.1), 0.000_01)
    );
}

#[test]
#[cfg(panic = "unwind")]
fn recovered_walls_disappear_from_render_collision_and_lighting_together() {
    use crate::lighting::{PointLight2d, TilemapOccluder2d, capture_lighting_2d};
    use crate::tilemap::TileDefinition;
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            viewport: Some(clip_view().viewport),
            ..Default::default()
        },
        Transform::default(),
    ));
    world.spawn((
        PointLight2d {
            radius: 128.,
            ..Default::default()
        },
        Transform::default(),
    ));
    let coord = TileCoord::new(0, 0);
    let wall = TileCell::new(TileIndex(0));
    let (map, log) = Tilemap::new(Vec2::ONE)
        .with_cell(coord, wall)
        .into_synced_bundle(&[TileDefinition {
            solid: true,
            ..Default::default()
        }]);
    let id = world
        .spawn((map, log.clone(), TilemapOccluder2d::default()))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let check = |world: &World, walls: usize| {
        let extracted = world.resource::<ExtractedSprites>();
        let chunks = extracted
            .tilemaps()
            .iter()
            .flat_map(|map| map.chunks.entries.values());
        assert_eq!(chunks.map(|c| c.data.geometry.len()).sum::<usize>(), walls);
        assert_eq!(world.resource::<SpriteBatches>().total_instances(), walls);
        assert_eq!(world.get::<Tilemap>(id).unwrap().cell_count(), walls);
        assert_eq!(log.snapshot().solid_count(), walls);
        assert_eq!(
            capture_lighting_2d(world).unwrap().occluders().is_empty(),
            walls == 0
        );
    };
    let poison = || {
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _state = log.snapshot();
                panic!("interrupted wall edit");
            }))
            .is_err()
        );
    };
    runtime.drive(Duration::ZERO).unwrap();
    check(runtime.world(), 1);
    poison();
    runtime.drive(Duration::ZERO).unwrap();
    check(runtime.world(), 0);
    assert!(log.snapshot().nav_rebuild_required());
    // A manual edit may also be the first observer of a recovered epoch.
    for _ in 0..2 {
        let result = runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let mut map = world.get_mut::<Tilemap>(id).unwrap();
                    assert_eq!(map.set_cell(coord, wall), None);
                })
            })
            .unwrap();
        assert!(result.post_operation_fault.is_none());
        runtime.drive(Duration::ZERO).unwrap();
        check(runtime.world(), 1);
        poison();
    }
    runtime.drive(Duration::ZERO).unwrap();
    check(runtime.world(), 0);
    runtime.finish().unwrap();
}

#[test]
fn direct_tile_changes_are_reobserved_even_after_dirty_chunks_are_cleared() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera {
            viewport: Some(clip_view().viewport),
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 2.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            },
            ..Default::default()
        },
        Transform::default(),
    ));
    let mut tiles = Tilemap::new(Vec2::ONE);
    tiles.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    tiles.set_cell(TileCoord::new(4, 0), TileCell::new(TileIndex::new(0)));
    let tilemap = world.spawn((tiles, Transform::default())).id();
    app.add_systems(
        CoreStage::Update,
        move |time: nara_ecs::Res<nara_app::RealTime>,
              mut maps: nara_ecs::Query<&mut Tilemap>,
              mut transforms: nara_ecs::Query<&mut Transform>| {
            let mut map = maps.get_mut(tilemap).unwrap();
            match time.frame {
                2 => {
                    map.tile_size = Vec2::new(0.2, 0.5);
                    map.layer.index = 7;
                    map.sort_key = -3;
                    map.y_sort_anchor = Some(Vec2::new(0.5, 1.0));
                    map.set_cell(
                        TileCoord::new(0, 0),
                        TileCell::new(TileIndex::new(0)).with_color(Color::rgb(1.0, 0.0, 0.0)),
                    );
                }
                3 => {
                    map.remove_cell(TileCoord::new(0, 0));
                }
                4 => {
                    *map = Tilemap::new(Vec2::ONE);
                    map.set_cell(TileCoord::new(10, 0), TileCell::new(TileIndex::new(0)));
                }
                5 => {
                    transforms
                        .get_mut(tilemap)
                        .unwrap()
                        .set_xy(Vec2::new(-10.0, 0.0));
                }
                _ => {}
            }
            map.clear_dirty_chunks();
        },
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let old_batches = runtime.world().resource::<SpriteBatches>().clone();
    assert_eq!(old_batches.total_instances(), 1);
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteRenderStats>()
            .extracted_tile_cells,
        2
    );

    runtime.drive(Duration::ZERO).unwrap();
    let queued = runtime.world().resource::<QueuedSpriteItems>().as_slice();
    assert_eq!(queued.len(), 2);
    assert!(
        queued
            .iter()
            .all(|item| item.layer == 7 && item.sort_key == -3 && item.world_sort_y == 1.25)
    );
    assert_eq!(queued[0].instance.color, Color::rgb(1.0, 0.0, 0.0));
    assert_eq!(queued[0].instance.x_axis, Vec2::new(0.1, 0.0));
    assert_eq!(queued[0].instance.y_axis, Vec2::new(0.0, 0.25));
    assert_eq!(
        old_batches.as_slice()[0].instances[0].x_axis,
        Vec2::new(0.5, 0.0)
    );

    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteBatches>()
            .total_instances(),
        1
    );
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteRenderStats>()
            .extracted_tile_cells,
        1
    );
    assert_eq!(
        runtime
            .world()
            .resource::<SpriteBatches>()
            .total_instances(),
        0
    );
    let extracted = runtime.world().resource::<ExtractedSprites>();
    let chunk = &extracted.tilemaps()[0]
        .chunks
        .entries
        .values()
        .next()
        .unwrap()
        .data;
    let replacement_revision = chunk.change;
    let replacement_geometry = &chunk.geometry;
    assert_eq!(replacement_geometry[0].center, Vec2::new(10.5, 0.5));
    let replacement_geometry = Arc::clone(replacement_geometry);

    runtime.drive(Duration::ZERO).unwrap();
    let batches = runtime.world().resource::<SpriteBatches>();
    assert_eq!(batches.total_instances(), 1);
    let moved = batches.as_slice()[0].tile_chunk.as_ref().unwrap();
    assert_eq!(moved.change, replacement_revision);
    assert!(!Arc::ptr_eq(&moved.geometry, &replacement_geometry));
    assert_eq!(moved.geometry[0].center, Vec2::splat(0.5));
    assert_eq!(
        runtime.world().resource::<QueuedSpriteItems>().as_slice()[0]
            .instance
            .center,
        Vec2::splat(0.5)
    );
    runtime.finish().unwrap();
}

fn clip_view() -> ExtractedView {
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    ExtractedView {
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        ..test_view()
    }
}

fn extracted(index: u32, center: Vec2, x_axis: Vec2, y_axis: Vec2) -> ExtractedSprite {
    ExtractedSprite {
        entity: Entity::from_raw_u32(index + 1).unwrap(),
        source_order: u64::from(index),
        world_center: center,
        world_x_axis: x_axis,
        world_y_axis: y_axis,
        ..placeholder_extracted_sprite()
    }
}

fn run_queue(
    sprites: &[ExtractedSprite],
    views: &[ExtractedView],
) -> (Vec<QueuedSpriteItem>, SpriteRenderStats) {
    let mut world = World::new();
    let mut extracted = ExtractedSprites::default();
    for sprite in sprites {
        extracted.push(sprite.clone());
    }
    let mut extracted_views = ExtractedViews::default();
    for view in views {
        extracted_views.push(*view);
    }
    world.insert_resource(extracted);
    world.insert_resource(extracted_views);
    world.init_resource::<QueuedSpriteItems>();
    world.init_resource::<SpriteRenderStats>();
    world.init_resource::<SpriteBatches>();
    world
        .run_system_once(crate::sprite_render::queue::queue_sprites)
        .unwrap();
    world
        .run_system_once(crate::sprite_render::queue::sort_and_batch_sprites)
        .unwrap();
    (
        world.resource::<QueuedSpriteItems>().as_slice().to_vec(),
        *world.resource::<SpriteRenderStats>(),
    )
}
