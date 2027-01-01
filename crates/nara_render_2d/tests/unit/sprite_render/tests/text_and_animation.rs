use super::*;
use crate::tilemap::{TileAnimationClock, TileAnimationFrame};
use nara_render_data::Text2d;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// SAFETY: The test observer only counts allocations on the calling thread. All operations
// forward directly to the system allocator with the caller's original layout and pointer.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|counter| {
            if let Some(n) = counter.get() {
                counter.set(Some(n.saturating_add(1)));
            }
        });
        // SAFETY: The layout is the one passed to GlobalAlloc::alloc.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: All allocations above came from System with the same layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn camera() -> Camera {
    Camera {
        target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        viewport: ViewportRect::new(0, 0, 128, 128),
        projection: nara_render_data::CameraProjection::Orthographic {
            height: 128.,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0,
        },
        ..Default::default()
    }
}

#[test]
fn glyph_quads_follow_affine_tint_depth_and_inherited_visibility() {
    use nara_scene::spatial::Visibility;
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(camera());
    let tint = Color::rgba(0.2, 0.3, 0.4, 0.8);
    let parent = world
        .spawn((
            Transform {
                translation: Vec2::new(10., 12.).extend(0.0),
                scale: Vec2::new(2., 3.).extend(1.0),
                rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            },
            nara_scene::spatial::RenderOrder2d {
                sub_order: 3.0,
                ..Default::default()
            },
        ))
        .id();
    let entity = world
        .spawn((
            Text2d {
                color: tint,
                font_size: 8.,
                layer: 4,
                sort_key: 2,
                ..Text2d::new("A B")
            },
            ChildOf(parent),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let quads = world.resource::<ExtractedSprites>().as_slice();
    assert_eq!(quads.len(), 2);
    for (i, q) in quads.iter().enumerate() {
        assert_eq!(q.entity, entity);
        assert_eq!(q.color, tint);
        assert_eq!((q.layer, q.sort_key, q.world_z), (4, 2, 3.));
        assert!(
            q.world_center
                .abs_diff_eq(Vec2::new(-0.5, 17. + 24. * i as f32), 0.0001)
        );
        assert!(q.world_x_axis.abs_diff_eq(Vec2::new(0., 5.), 0.0001));
        assert!(q.world_y_axis.abs_diff_eq(Vec2::new(-10.5, 0.), 0.0001));
    }
    assert_ne!(quads[0].texture_region, quads[1].texture_region);
    assert_eq!(world.resource::<QueuedSpriteItems>().len(), 2);
    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .insert(Visibility::Hidden);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<ExtractedSprites>().is_empty());
}

#[test]
fn animated_cells_keep_chunk_and_queue_storage_while_uvs_advance() {
    let mut app = sprite_app();
    let image = nara_asset::allocate_anonymous_handle().unwrap();
    insert_loaded_image(&mut app, image);
    let set = nara_asset::allocate_anonymous_handle().unwrap();
    let mut sets = Assets::<TileSet>::default();
    let atlas = TileSet::from_image(image, TileAtlasLayout::grid(Vec2::ONE, 4, 1));
    let frame = |tile_id, duration_ms| TileAnimationFrame {
        tile_id,
        duration_ms,
    };
    assert!(atlas.clone().with_tile_animation(0, [frame(4, 1)]).is_err());
    let atlas = atlas
        .with_tile_animation(0, [frame(1, 5), frame(2, 10)])
        .unwrap();
    assert_eq!(atlas.resolve_animated_tile(0, 5), 2);
    assert_eq!(atlas.resolve_animated_tile(3, 5), 3);
    sets.insert(set, atlas);
    let world = app.world_mut().unwrap();
    world.insert_resource(sets);
    world.spawn(camera());
    let mut map = Tilemap::new(Vec2::ONE).with_tileset(set);
    map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex(0)));
    map.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex(3)));
    world.spawn(map);
    app.update_with_delta(Duration::ZERO).unwrap();
    let chunks = Arc::clone(&app.world().resource::<ExtractedSprites>().tilemaps()[0].chunks);
    let mut storage = None;
    for (dt, paused, speed, expected) in [
        (9, false, 0.5, 0.25),
        (20, true, 1., 0.25),
        (1, false, 0.5, 0.5),
        (4, false, 2., 0.5),
        (1, false, 2., 0.25),
    ] {
        {
            let mut clock = app
                .world_mut()
                .unwrap()
                .resource_mut::<TileAnimationClock>();
            clock.paused = paused;
            clock.speed = speed;
        }
        app.update_with_delta(Duration::from_millis(dt)).unwrap();
        let extracted = app.world().resource::<ExtractedSprites>();
        let map = &extracted.tilemaps()[0];
        assert!(Arc::ptr_eq(&chunks, &map.chunks));
        let chunk = chunks.entries.values().next().unwrap();
        assert_eq!(map.tile_view(chunk, 0).instance.uv.min.x, expected);
        assert_eq!(map.tile_view(chunk, 1).instance.uv.min.x, 0.75);
        let queue = app.world().resource::<QueuedSpriteItems>().as_slice();
        assert_eq!(queue.len(), 2);
        assert_eq!(*storage.get_or_insert(queue.as_ptr()), queue.as_ptr());
        assert!(queue[0].tile_chunk.is_none());
        assert!(queue[1].tile_chunk.is_some());
        assert_eq!(queue[0].instance.uv.min.x, expected);
    }

    // Isolate extraction from the scheduler, renderer and inspection-only flattening.
    use nara_ecs::{IntoSystem, bevy_ecs::system::System as _};
    let world = app.world_mut().unwrap();
    let mut requests = IntoSystem::<(), (), _>::into_system(extract::request_textures);
    let mut extract = IntoSystem::<(), (), _>::into_system(extract_sprites);
    requests.initialize(world);
    extract.initialize(world);
    let mut step = |elapsed_ms| {
        world.resource_mut::<TileAnimationClock>().elapsed_ms = elapsed_ms;
        requests.run((), world).unwrap();
        extract.run((), world).unwrap();
        let snapshot = world.resource::<ExtractedSprites>();
        let map = &snapshot.tilemaps()[0];
        let chunk = map.chunks.entries.values().next().unwrap();
        assert!(Arc::ptr_eq(&chunks, &map.chunks));
        (
            map.tile_view(chunk, 0).instance.uv.min.x,
            Arc::as_ptr(&snapshot.snapshot),
            snapshot.tilemaps().as_ptr(),
        )
    };
    // Extraction swaps the published and scratch buffers on every frame.
    let warm = [0, 5].map(&mut step);
    ALLOCATIONS.set(Some(0));
    let frames = [15, 20, 30, 35].map(step);
    let allocations = ALLOCATIONS.replace(None);
    assert_eq!(allocations, Some(0));
    for (i, (uv, snapshot, maps)) in frames.into_iter().enumerate() {
        assert_eq!(uv, [0.25, 0.5][i % 2]);
        assert_eq!(snapshot, warm[i % 2].1);
        assert_eq!(maps, warm[i % 2].2);
    }
}

#[test]
fn animation_upload_budget_tracks_only_dynamic_instances() {
    for animated in [0, 10, 100] {
        let mut app = sprite_app();
        let image = nara_asset::allocate_anonymous_handle().unwrap();
        insert_loaded_image(&mut app, image);
        let set = nara_asset::allocate_anonymous_handle().unwrap();
        let mut sets = Assets::<TileSet>::default();
        let atlas = TileSet::from_image(image, TileAtlasLayout::grid(Vec2::ONE, 2, 1))
            .with_tile_animation(
                0,
                [TileAnimationFrame {
                    tile_id: 1,
                    duration_ms: 60,
                }],
            )
            .unwrap();
        sets.insert(set, atlas);
        let world = app.world_mut().unwrap();
        world.insert_resource(sets);
        world.spawn(camera());
        let mut map = Tilemap::new(Vec2::ONE).with_tileset(set);
        for i in 0..100 {
            let tile = TileIndex(u32::from(i >= animated));
            map.set_cell(
                TileCoord::new(i as i32 % 10, i as i32 / 10),
                TileCell::new(tile),
            );
        }
        world.spawn(map);
        app.update_with_delta(Duration::ZERO).unwrap();
        let stats = app.world().resource::<SpriteRenderStats>().tile_animation;
        assert_eq!(
            (stats.static_tiles, stats.animated_tiles),
            (100 - animated, animated)
        );
        assert_eq!(stats.frame_eval_count, animated);
        assert_eq!(stats.dynamic_upload_bytes, 56 * animated);
    }
}

#[test]
fn moving_text_reuses_local_quads_and_invalidates_on_content_and_atlas_changes() {
    use nara_render_data::FontAtlas2d;
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(camera());
    let (mut fallback, image) = FontAtlas2d::bitmap_ascii().unwrap();
    let fallback_image = fallback.image;
    let metrics = fallback.glyphs[&'X'];
    fallback.glyphs.insert('中', metrics);
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(fallback.image, image);
    world
        .resource_mut::<Assets<FontAtlas2d>>()
        .insert(handle, fallback);
    let entity = world
        .spawn(Text2d {
            fallback_fonts: vec![handle],
            ..Text2d::new("A中")
        })
        .id();
    let step = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let stats = app.world().resource::<SpriteRenderStats>().text_layout;
        (stats.cache_hits, stats.cache_misses)
    };
    assert_eq!(step(&mut app), (0, 1));
    let quads = app.world().resource::<ExtractedSprites>().as_slice();
    assert_eq!(quads.len(), 2);
    assert_ne!(quads[0].material.texture, quads[1].material.texture);
    assert_eq!(
        quads[1].material.texture,
        Some(nara_asset::TextureRef::handle(fallback_image))
    );
    let images = &mut *app
        .world_mut()
        .unwrap()
        .resource_mut::<Assets<ImageAsset>>();
    let reloaded = images.get(fallback_image).unwrap().clone();
    images.insert(fallback_image, reloaded);
    assert_eq!(step(&mut app), (0, 1));
    for i in 1..=10 {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(entity)
            .unwrap()
            .translation
            .x = i as f32;
        assert_eq!(step(&mut app), (1, 0));
    }
    app.world_mut()
        .unwrap()
        .get_mut::<Text2d>(entity)
        .unwrap()
        .text
        .push('B');
    assert_eq!(step(&mut app), (0, 1));
    app.world_mut()
        .unwrap()
        .get_mut::<Text2d>(entity)
        .unwrap()
        .max_width = Some(16.);
    assert_eq!(step(&mut app), (0, 1));
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<FontAtlas2d>>()
        .get_mut(handle)
        .unwrap()
        .px_size *= 2.;
    assert_eq!(step(&mut app), (0, 1));
    app.world_mut()
        .unwrap()
        .get_mut::<Text2d>(entity)
        .unwrap()
        .font = Some(handle);
    assert_eq!(step(&mut app), (0, 1));
}

#[test]
fn layout_cache_tracks_residency_generation_and_trims_under_pressure() {
    use nara_render_data::GlyphResidencyCache;
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.insert_resource(GlyphResidencyCache::new(64));
    world.spawn(camera());
    world.spawn(Text2d::new("first"));
    world.spawn(Text2d::new("second"));
    let step = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let stats = app.world().resource::<SpriteRenderStats>().text_layout;
        (stats.cache_hits, stats.cache_misses)
    };
    assert_eq!(step(&mut app), (0, 2));
    assert_eq!(step(&mut app), (2, 0));
    app.world_mut()
        .unwrap()
        .resource_mut::<GlyphResidencyCache>()
        .invalidate_for_device_recovery();
    assert_eq!(step(&mut app), (0, 2));
    #[cfg(feature = "wgpu")]
    {
        use nara_core::MemoryPressureLevel::*;
        use nara_render_core::gpu::RenderMemoryPressure;
        app.world_mut()
            .unwrap()
            .insert_resource(RenderMemoryPressure(Elevated));
        assert_eq!(step(&mut app), (2, 0));
        assert_eq!(step(&mut app), (1, 1));
        app.world_mut()
            .unwrap()
            .insert_resource(RenderMemoryPressure(Critical));
        assert_eq!(step(&mut app), (1, 1));
        assert_eq!(step(&mut app), (0, 2));
    }
}

#[test]
fn pixel_crisp_snaps_projected_edges_and_preserves_odd_pixel_centers() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(camera());
    world.spawn((
        Text2d {
            font_size: 8.,
            ..Text2d::new("A")
        },
        Transform::from_xy(0.35, -0.75),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let item = &app.world().resource::<QueuedSpriteItems>().as_slice()[0];
    assert_eq!(
        item.material.sampler,
        nara_asset::image::SamplerDescriptor::NEAREST_CLAMP
    );
    let quad = item.instance;
    assert_eq!(quad.center * 64., Vec2::splat(2.5));
    assert_eq!(
        (quad.center - quad.x_axis + quad.y_axis) * 64.,
        Vec2::new(0., 6.)
    );
}

#[test]
fn resident_fallback_precedes_missing_primary_page_and_returns_on_reload() {
    use nara_render_data::FontAtlas2d;
    let mut app = sprite_app();
    let w = app.world_mut().unwrap();
    w.spawn(camera());
    let (a, img) = FontAtlas2d::bitmap_ascii().unwrap();
    let (b, bimg) = FontAtlas2d::bitmap_ascii().unwrap();
    let (primary, fallback) = (a.image, b.image);
    let [ha, hb] = std::array::from_fn(|_| nara_asset::allocate_anonymous_handle().unwrap());
    w.resource_mut::<Assets<FontAtlas2d>>().insert(ha, a);
    w.resource_mut::<Assets<FontAtlas2d>>().insert(hb, b);
    w.resource_mut::<Assets<ImageAsset>>()
        .insert(fallback, bimg);
    w.spawn(Text2d {
        font: Some(ha),
        fallback_fonts: vec![hb],
        ..Text2d::new("A")
    });
    for image in [fallback, primary] {
        if image == primary {
            app.world_mut()
                .unwrap()
                .resource_mut::<Assets<ImageAsset>>()
                .insert(primary, img.clone());
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let sprites = app.world().resource::<ExtractedSprites>();
        assert_eq!(
            sprites.as_slice()[0].material.texture,
            Some(nara_asset::TextureRef::handle(image))
        );
        assert_eq!(
            app.world()
                .resource::<SpriteRenderStats>()
                .text_layout
                .cache_misses,
            1
        );
    }
}

#[test]
fn platform_critical_trims_layout_and_dynamic_pages_without_render_override() {
    use nara_render_data::{FontAtlas2d, GlyphResidencyCache};
    let mut app = sprite_app();
    let w = app.world_mut().unwrap();
    w.spawn(camera());
    let (mut atlas, image) = FontAtlas2d::bitmap_ascii().unwrap();
    atlas.dynamic = true;
    let bytes = image.pixels().len() as u64;
    w.insert_resource(GlyphResidencyCache::new(bytes * 2));
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    w.resource_mut::<Assets<ImageAsset>>()
        .insert(atlas.image, image);
    w.resource_mut::<Assets<FontAtlas2d>>()
        .insert(handle, atlas);
    let e = w
        .spawn(Text2d {
            font: Some(handle),
            ..Text2d::new("A")
        })
        .id();
    w.spawn(Text2d::new("B"));
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world_mut().unwrap();
    w.despawn(e);
    w.insert_resource(nara_window::PlatformServiceState {
        memory_pressure: nara_window::MemoryPressureLevel::Critical,
        ..Default::default()
    });
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert_eq!(
        app.world()
            .resource::<GlyphResidencyCache>()
            .metrics()
            .evictions,
        1
    );
    assert_eq!(
        app.world()
            .resource::<SpriteRenderStats>()
            .text_layout
            .cache_misses,
        1
    );
}

#[test]
fn crisp_run_has_stable_integer_advance_across_viewports_and_anchors() {
    use nara_render_data::Text2dAnchor;
    for (width, x) in [(800, -0.5), (1920, -2.5), (801, -0.5)] {
        for anchor in [Text2dAnchor::BaselineLeft, Text2dAnchor::Center] {
            let mut app = sprite_app();
            let w = app.world_mut().unwrap();
            let mut view = camera();
            view.viewport = ViewportRect::new(0, 0, width, 128);
            w.spawn(view);
            w.spawn((
                Text2d {
                    font_size: 8.,
                    anchor,
                    ..Text2d::new("AB")
                },
                Transform::from_xy(x, 0.),
            ));
            app.update_with_delta(Duration::ZERO).unwrap();
            let items = app.world().resource::<QueuedSpriteItems>().as_slice();
            let edge = |i: usize| {
                let q = items[i].instance;
                (q.center.x - q.x_axis.x + 1.) * width as f32 * 0.5
            };
            assert!(
                (edge(1) - edge(0) - 6.).abs() < 0.001,
                "{width}: {}, {}",
                edge(0),
                edge(1)
            );
        }
    }
}

#[test]
fn replacing_font_slot_invalidates_registered_page_even_without_image_change() {
    use nara_render_data::{FontAtlas2d, GlyphRasterLane, GlyphResidencyCache};
    let mut app = sprite_app();
    let w = app.world_mut().unwrap();
    w.spawn(camera());
    let (atlas, image) = FontAtlas2d::bitmap_ascii().unwrap();
    let bytes = image.pixels().len() as u64;
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    w.resource_mut::<Assets<ImageAsset>>()
        .insert(atlas.image, image);
    w.resource_mut::<Assets<FontAtlas2d>>()
        .insert(handle, atlas.clone());
    w.spawn(Text2d {
        font: Some(handle),
        ..Text2d::new("AA")
    });
    let cache = w.resource::<GlyphResidencyCache>().clone();
    app.update_with_delta(Duration::ZERO).unwrap();
    let before = cache.metrics();
    assert_eq!(before.resident_bytes, bytes);
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<FontAtlas2d>>()
        .insert(handle, atlas.with_raster_lane(GlyphRasterLane::BitmapFont));
    app.update_with_delta(Duration::ZERO).unwrap();
    let after = cache.metrics();
    assert!(after.generation > before.generation);
    assert_eq!(after.resident_bytes, bytes);
    assert_eq!(after.lane(GlyphRasterLane::PixelCrisp).resident_bytes, 0);
    assert_eq!(
        after.lane(GlyphRasterLane::BitmapFont).resident_bytes,
        bytes
    );
}
