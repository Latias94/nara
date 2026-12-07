use super::*;
use nara_core::Mat3;
use nara_ecs::bevy_ecs::system::RunSystemOnce;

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
        (Vec2::new(f32::NAN, 5.0), half_x, half_y, true),
        (Vec2::new(f32::INFINITY, 5.0), half_x, half_y, true),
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
fn each_view_keeps_its_order_while_offscreen_material_diagnostics_run_once() {
    let materials = palette_materials("test.visibility-material", AlphaMode2d::Blend);
    let missing = nara_asset::allocate_anonymous_handle().unwrap();
    let binding = materials
        .current("test.visibility-material")
        .unwrap()
        .bind(
            &PaletteParameters {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 0.0,
            },
            BTreeMap::from([("palette".to_owned(), missing)]),
        )
        .unwrap();
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    let cameras = [(7, Vec2::ZERO), (-2, Vec2::new(10.0, 0.0))].map(|(order, translation)| {
        world
            .spawn((
                Camera2d {
                    order,
                    target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                    viewport: Some(clip_view().viewport),
                    viewport_height: 2.0,
                    ..Camera2d::default()
                },
                Transform2d::from_translation(translation),
            ))
            .id()
    });
    let sprites = [
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE).with_layer(2),
            Vec2::ZERO,
        ),
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE).with_layer(-1),
            Vec2::new(10.0, 0.0),
        ),
        (
            Sprite::from_color(Vec2::new(12.0, 0.2), Color::WHITE).with_layer(1),
            Vec2::new(5.0, 0.0),
        ),
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE)
                .with_layer(1)
                .with_y_sort_anchor(Vec2::new(0.0, 10.0)),
            Vec2::ZERO,
        ),
        (
            Sprite::from_color(Vec2::splat(0.2), Color::WHITE)
                .with_layer(1)
                .with_sort_key(1)
                .with_y_sort_anchor(Vec2::new(0.0, 20.0)),
            Vec2::ZERO,
        ),
        (
            Sprite::from_texture(missing, Vec2::splat(2.0)),
            Vec2::splat(100.0),
        ),
        (
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE)
                .with_texture_region(TextureRegion::new(Vec2::ZERO, Vec2::splat(-1.0))),
            Vec2::splat(100.0),
        ),
        (
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            Vec2::splat(100.0),
        ),
    ]
    .map(|(sprite, translation)| {
        world
            .spawn((sprite, Transform2d::from_translation(translation)))
            .id()
    });
    world.entity_mut(sprites[7]).insert(binding);
    app.add_systems(CoreStage::Update, move |world: &mut World| {
        if world.resource::<nara_app::RealTime>().frame == 2 {
            for camera in cameras {
                world.entity_mut(camera).remove::<Camera2d>();
            }
        }
    })
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    assert_eq!(
        world
            .resource::<ExtractedSprites>()
            .as_slice()
            .iter()
            .map(|draw| draw.entity)
            .collect::<Vec<_>>(),
        sprites[..7]
    );
    let stats = world.resource::<SpriteRenderStats>();
    assert_eq!(stats.unprepared_textures, 2);
    assert_eq!(stats.invalid_texture_regions, 1);
    assert_eq!(stats.queued_items, 6);
    let queued = world.resource::<QueuedSpriteItems>().as_slice();
    assert_eq!(
        queued
            .iter()
            .map(|item| (item.view_index, item.entity))
            .collect::<Vec<_>>(),
        vec![
            (0, sprites[1]),
            (0, sprites[2]),
            (1, sprites[3]),
            (1, sprites[2]),
            (1, sprites[4]),
            (1, sprites[0]),
        ]
    );
    assert_eq!(
        queued
            .iter()
            .map(|item| item.view_order)
            .collect::<Vec<_>>(),
        vec![-2, -2, 7, 7, 7, 7]
    );
    runtime.drive(Duration::ZERO).unwrap();

    let world = runtime.world();
    assert!(world.resource::<ExtractedViews>().is_empty());
    assert!(world.resource::<QueuedSpriteItems>().is_empty());
    let stats = world.resource::<SpriteRenderStats>();
    assert_eq!(stats.unprepared_textures, 2);
    assert_eq!(stats.invalid_texture_regions, 1);
    runtime.finish().unwrap();
}

#[test]
fn direct_tile_changes_are_reobserved_even_after_dirty_chunks_are_cleared() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Camera2d {
            viewport: Some(clip_view().viewport),
            viewport_height: 2.0,
            ..Default::default()
        },
        Transform2d::default(),
    ));
    let mut tiles = Tilemap::new(Vec2::ONE);
    tiles.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    tiles.set_cell(TileCoord::new(4, 0), TileCell::new(TileIndex::new(0)));
    let tilemap = world.spawn((tiles, Transform2d::default())).id();
    app.add_systems(
        CoreStage::Update,
        move |time: nara_ecs::Res<nara_app::RealTime>,
              mut maps: nara_ecs::Query<&mut Tilemap>,
              mut transforms: nara_ecs::Query<&mut Transform2d>| {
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
                    transforms.get_mut(tilemap).unwrap().translation = Vec2::new(-10.0, 0.0);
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
