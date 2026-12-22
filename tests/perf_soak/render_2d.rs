//! Synchronous 2D workloads. Frame budgets exclude setup and cold caches.
use super::{App, Bench, FixedTime, benchmark, step};
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Color, Vec2};
use nara_render_2d::{
    Camera2d, Camera2dPlugin, MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances,
    animation::{
        Clip, Frame, PlaybackMode, SpriteAnimation2dProjectionPlugin, SpriteAnimationClock,
        SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator,
    },
    sprite::{Sprite, TextureRegion},
    tilemap::{TileCell, TileCoord, TileIndex, TileRect, Tilemap},
};
use nara_render_core::{
    Extent2d, RenderImage2d, RenderImagePacket, RenderImageTargets, RenderTarget, ViewDimension,
    view::AdditionalViews,
};
use nara_scene::spatial::SpatialPlugin;
use std::{hint::black_box, time::Duration};

fn frames(
    bench: &mut Bench,
    name: &str,
    per_frame: (usize, usize),
    counters: &[(&str, usize)],
    mut tick: impl FnMut(),
) {
    const SAMPLES: usize = 32;
    for _ in 0..8 {
        tick();
    }
    let (allocs, reallocs) = per_frame;
    bench.steady(
        name,
        SAMPLES,
        SAMPLES * allocs,
        SAMPLES * reallocs,
        &mut tick,
    );
    bench.counters(counters);
    bench.soak(name, 4, || {
        for _ in 0..4 {
            tick();
        }
    });
    bench.counters(counters);
    bench.counters(&[("frames_per_sample", 4)]);
}

#[test]
fn multimesh_2d() {
    benchmark(|bench| {
        const COUNT: usize = 1000;
        const EDITS: usize = COUNT / 100;
        let instances = (0..COUNT)
            .map(|i| MultiMesh2dInstance {
                translation: Vec2::new((i % 40) as f32, (i / 40) as f32),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let mut mesh =
            MultiMesh2d::default().with_instances(MultiMesh2dInstances::new(instances).unwrap());
        let mut visible = Vec::with_capacity(COUNT);
        let mut extract = |mesh: &MultiMesh2d| {
            visible.clear();
            visible.extend_from_slice(mesh.visible_instances());
            assert_eq!(visible.len(), COUNT);
            black_box(visible.as_slice());
        };
        frames(
            bench,
            "multimesh_2d",
            (0, 0),
            &[("instances", COUNT)],
            || {
                extract(&mesh);
            },
        );

        let mut first = 0;
        let mut edit = || {
            let end = first + EDITS;
            let mut patch = [MultiMesh2dInstance::default(); EDITS];
            patch.copy_from_slice(&mesh.visible_instances()[first..end]);
            for instance in &mut patch {
                instance.translation.y += 0.25;
            }
            let before = mesh.instances.revision();
            mesh.instances.set_range(first, &patch).unwrap();
            assert_eq!(mesh.instances.dirty_range_since(before), first..end);
            first = end % COUNT;
            extract(&mesh);
        };
        // Saturate the bounded revision history before charging span and revision storage.
        for _ in 0..512 {
            edit();
        }
        frames(
            bench,
            "multimesh_2d_edit_1pct",
            (5, 1),
            &[("instances", COUNT), ("edits", EDITS)],
            edit,
        );
    });
}

#[test]
fn sprite_animator_2d() {
    benchmark(|bench| {
        const COUNT: usize = 256;
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpriteAnimationPlugin,
            SpriteAnimation2dProjectionPlugin,
        ))
        .unwrap();
        let regions = [0.0, 0.25, 0.5, 0.75]
            .map(|x| TextureRegion::new(Vec2::new(x, 0.0), Vec2::new(0.25, 1.0)));
        let clip = Clip::new(
            PlaybackMode::Loop,
            regions.map(|region| Frame::new(region, FixedTime::DEFAULT_TIMESTEP).unwrap()),
        )
        .unwrap();
        let world = app.world_mut().unwrap();
        let set = SpriteAnimationSet::new([("fly".into(), clip)]).unwrap();
        let handle = add_asset(world, set).unwrap();
        for _ in 0..COUNT {
            world.spawn((
                Sprite::from_color(Vec2::ONE, Color::WHITE),
                SpriteAnimator::new(handle, "fly").with_clock(SpriteAnimationClock::Fixed),
            ));
        }
        let mut sprites = world.query::<&Sprite>();
        let mut index = 0;
        frames(
            bench,
            "sprite_animator_2d",
            (0, 0),
            &[("sprites", COUNT)],
            || {
                step(&mut app);
                index = (index + 1) % regions.len();
                let expected = Some(regions[index]);
                let matching = sprites
                    .iter(app.world())
                    .filter(|sprite| sprite.texture_region == expected)
                    .count();
                assert_eq!(matching, COUNT);
            },
        );
    });
}

#[cfg(feature = "presentation-2d")]
fn extraction_app() -> App {
    use nara_render_2d::{ExtractSpritesWithoutViews, sprite_render::SpriteRenderPlugin};
    use nara_render_core::{RenderPlugin, image::ImagePreparePlugin};

    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        Camera2dPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    app.init_resource::<ExtractSpritesWithoutViews>().unwrap();
    app
}

#[cfg(feature = "presentation-2d")]
#[test]
fn world_text_2d() {
    use nara_render_2d::{
        Text2d,
        sprite_render::{SpriteRenderStats, batching::ExtractedSprites},
    };
    use nara_scene::spatial::Transform;

    benchmark(|bench| {
        let mut app = extraction_app();
        let world = app.world_mut().unwrap();
        let fixed = world.spawn(Text2d::new("Relay 中継 שלום 01")).id();
        let moving = world.spawn(Text2d::new("שער 02 夜航 Gate")).id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let cold = app.world().resource::<SpriteRenderStats>().text_layout;
        assert_eq!((cold.cache_hits, cold.cache_misses), (0, 2));
        let center = |app: &App, entity| {
            app.world()
                .resource::<ExtractedSprites>()
                .as_slice()
                .iter()
                .find(|quad| quad.entity == entity)
                .unwrap()
                .world_center
        };
        let origin = center(&app, moving);
        let stationary = center(&app, fixed);
        let mut x = 0.0;
        frames(
            bench,
            "world_text_2d",
            (16, 2),
            &[("cache_hits", 2), ("cache_misses", 0)],
            || {
                x += 1.0;
                app.world_mut()
                    .unwrap()
                    .get_mut::<Transform>(moving)
                    .unwrap()
                    .translation
                    .x = x;
                app.update_with_delta(Duration::ZERO).unwrap();
                let stats = app.world().resource::<SpriteRenderStats>().text_layout;
                assert_eq!((stats.cache_hits, stats.cache_misses), (2, 0));
                assert_eq!(center(&app, fixed), stationary);
                assert!(center(&app, moving).abs_diff_eq(origin + Vec2::X * x, 1e-4));
            },
        );
    });
}

fn filled_map() -> Tilemap {
    let mut map = Tilemap::new(Vec2::ONE);
    for y in 0..64 {
        for x in 0..64 {
            map.set_cell(TileCoord::new(x, y), TileCell::new(TileIndex(0)));
        }
    }
    map.clear_dirty_chunks();
    map
}

#[test]
fn tilemap_edit_sync() {
    use nara_render_2d::tilemap::{TileDefinition, TilemapMutationLog};

    benchmark(|bench| {
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        let definitions = [TileDefinition::default(), solid];
        let (mut map, log) = filled_map().into_synced_bundle(&definitions);
        #[cfg(feature = "nav-2d")]
        let mut sync = {
            use nara_nav::{GridCell, GridNav2d};

            let mut grid = GridNav2d::new(64, 64, 1.0, Vec2::ZERO).unwrap();
            move |log: &TilemapMutationLog| {
                let scanned = grid.update_tilemap_region(log, 0.4).unwrap();
                (scanned, !grid.is_walkable(GridCell::new(32, 31), 1))
            }
        };
        // A renderer-only profile can still exercise the mutation log.
        #[cfg(not(feature = "nav-2d"))]
        let mut sync = {
            use nara_render_2d::tilemap::TilemapConsumer;

            let mut cells = [false; 64 * 64];
            move |log: &TilemapMutationLog| {
                let mut state = log.snapshot();
                let bounds = state.pending(TilemapConsumer::Nav).unwrap();
                let mut scanned = 0;
                for y in bounds.min.1..=bounds.max.1 {
                    for x in bounds.min.0..=bounds.max.0 {
                        cells[(y * 64 + x) as usize] = state.solid((x, y));
                        scanned += 1;
                    }
                }
                state.commit(TilemapConsumer::Nav, scanned);
                (scanned, cells[31 * 64 + 32])
            }
        };
        assert_eq!(sync(&log), (64 * 64, false));
        let mut blocked = false;
        let tick = || {
            blocked = !blocked;
            let tile = TileIndex(u32::from(blocked));
            map.set_cell(TileCoord::new(32, 31), TileCell::new(tile));
            assert_eq!(sync(&log), (1, blocked));
            let r = log.revisions();
            assert_eq!(r.nav_rev, r.edit_revision);
            assert_eq!(r.nav.last_dirty_bounds, Some(TileRect::cell(32, 31)));
            assert_eq!(r.nav.last_scanned_cells, 1);
        };
        // Close and reopen the door so the sparse collision chunk returns to its initial size.
        frames(
            bench,
            "tilemap_edit_sync",
            (2, 0),
            &[
                ("dirty_cells", 1),
                ("scanned_cells", 1),
                ("grid_nav", usize::from(cfg!(feature = "nav-2d"))),
            ],
            tick,
        );
    });
}

#[cfg(feature = "presentation-2d")]
#[test]
fn tilemap_render_sync() {
    use nara_render_2d::tilemap::DEFAULT_CHUNK_SIZE;

    benchmark(|bench| {
        const CHUNK: usize = (DEFAULT_CHUNK_SIZE * DEFAULT_CHUNK_SIZE) as usize;
        let mut app = extraction_app();
        let map = filled_map();
        let log = map.mutation_log().clone();
        let entity = app.world_mut().unwrap().spawn(map).id();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(log.revisions().render.last_scanned_cells, 64 * 64);
        let mut flipped = false;
        frames(
            bench,
            "tilemap_render_sync",
            (32, 16),
            &[("dirty_cells", 1), ("scanned_cells", CHUNK)],
            || {
                flipped = !flipped;
                let cell = TileCell::new(TileIndex(0)).with_flip(flipped, false);
                let revision = log.revisions().edit_revision;
                app.world_mut()
                    .unwrap()
                    .get_mut::<Tilemap>(entity)
                    .unwrap()
                    .set_cell(TileCoord::new(32, 31), cell);
                app.update_with_delta(Duration::ZERO).unwrap();
                let r = log.revisions();
                assert_eq!(r.edit_revision, revision + 1);
                assert_eq!(r.render_rev, r.edit_revision);
                assert_eq!(r.render.last_dirty_bounds, Some(TileRect::cell(32, 31)));
                assert_eq!(r.render.last_scanned_cells, CHUNK);
            },
        );
    });
}

#[test]
fn multi_viewport_2d() {
    benchmark(|bench| {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Camera2dPlugin)).unwrap();
        let mut targets = RenderImageTargets::default();
        let cameras = [(800, 600), (320, 180)].map(|(width, height)| {
            let image = RenderImage2d::allocate_handle().unwrap();
            let extent = Extent2d::new(width, height).unwrap();
            targets.insert(RenderImagePacket::new(image, extent).unwrap());
            let target = RenderTarget::Image(image);
            let camera = Camera2d::default().with_target(target);
            let id = app.world_mut().unwrap().spawn(camera).id();
            (id, target, extent)
        });
        app.insert_resource(targets).unwrap();
        frames(bench, "multi_viewport_2d", (0, 0), &[("views", 2)], || {
            app.update_with_delta(Duration::ZERO).unwrap();
            let views = app
                .world()
                .resource::<AdditionalViews>()
                .views(ViewDimension::TwoD)
                .unwrap();
            assert_eq!(views.len(), 2);
            for (id, target, extent) in cameras {
                let view = views.iter().find(|v| v.camera_entity == id).unwrap();
                assert_eq!(view.target, target);
                assert_eq!(view.viewport.extent(), extent);
                let point = Vec2::new(72.0, -36.0);
                let pixel = view.world_to_viewport(point).unwrap();
                let world = view.viewport_to_world(pixel).unwrap();
                assert!(world.abs_diff_eq(point, 1e-4));
            }
        });
    });
}
