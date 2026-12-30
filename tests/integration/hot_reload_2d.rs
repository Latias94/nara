//! Link the full headless consumer graph outside the cook-only feature profile.
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetStates, Assets, LoadState, RuntimeAssetSource,
    load_asset_product_sync,
    tilemap::{TileSetAsset, TilemapMutationLog},
    watch::ProjectImportWatchPlugin,
};
use nara_core::Vec2;
use nara_ecs::{Component, Entity, World};
use nara_nav::{GridCell, GridNav2d, Nav2dPlugin};
use nara_physics2d::{Physics2dPlugin, PhysicsWorld2d, TilemapColliders2d};
use nara_render_2d::{
    FlatViewPlugin, TilemapOccluderSource2d,
    lighting::TilemapOccluder2d,
    sprite_render::{
        ExtractSpritesWithoutViews, SpriteRenderPlugin,
        batching::{ExtractedSpriteKind, ExtractedSprites},
    },
    tilemap::{TileCoord, Tilemap, TilemapSourceHydrationPlugin},
};
use nara_render_core::{
    RenderPlugin,
    image::{ImagePlugin, ImagePreparePlugin},
};
use nara_scene::{
    ComponentRegistryPlugin,
    HotReloadInstancePolicy::*,
    HotReloadRestore, HotReloadStatePreserver, SceneAsset, SceneHotReloadCoordinator,
    SceneHotReloadPlugin, SceneInstanceId, SceneManager, ScenePlugin,
    components::TilemapSource,
    spatial::{GlobalTransform, SpatialPlugin, Transform},
    switch_scene_asset_sync,
};
use nara_test_support::nara_cook::{
    preview::project_preview_importers, test_fixtures::live_maps::*,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Component, Debug, PartialEq, Eq)]
struct Health(u32);
struct PreservePlayer;
impl HotReloadStatePreserver for PreservePlayer {
    fn capture(&self, world: &World, instance: SceneInstanceId) -> HotReloadRestore {
        let (_, player) = actors(world, instance);
        let saved = (
            *world.get::<Transform>(player).unwrap(),
            *world.get::<Health>(player).unwrap(),
        );
        Box::new(move |world, next| {
            let (_, replacement) = actors(world, next);
            assert_ne!(player, replacement);
            world.entity_mut(replacement).insert(saved);
        })
    }
}

fn actors(world: &World, instance: SceneInstanceId) -> (Entity, Entity) {
    let entities = world.resource::<SceneManager>().entities(instance).unwrap();
    assert_eq!(entities.len(), 2);
    let map = *entities
        .values()
        .find(|&&e| world.get::<TilemapSource>(e).is_some())
        .unwrap();
    (map, *entities.values().find(|&&e| e != map).unwrap())
}

fn main_id(world: &World) -> SceneInstanceId {
    world.resource::<SceneManager>().main_instance().unwrap()
}

fn load_map(app: &mut App) -> SceneInstanceId {
    let world = app.world_mut().unwrap();
    let h = load_asset_product_sync::<SceneAsset>(world, scene()).unwrap();
    let asset = world
        .resource::<Assets<SceneAsset>>()
        .get(h)
        .unwrap()
        .clone();
    switch_scene_asset_sync(world, SOURCE.parse().unwrap(), &asset).unwrap()
}

fn start(root: &Path) -> App {
    let registry = project_preview_importers(&Default::default()).unwrap();
    let source =
        RuntimeAssetSource::from_project_dir_with_importers(root, "assets", registry, "test")
            .unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        SpatialPlugin,
        ScenePlugin,
    ))
    .unwrap();
    app.set_asset_source(source).unwrap();
    app.add_plugins((
        ProjectImportWatchPlugin,
        SceneHotReloadPlugin::default(),
        ImagePlugin,
        nara_sprite_anim::SpriteAnimationPlugin,
        TilemapSourceHydrationPlugin,
        Physics2dPlugin,
        Nav2dPlugin,
    ))
    .unwrap();
    app.add_plugins((
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    app.init_resource::<ExtractSpritesWithoutViews>().unwrap();
    let world = app.world_mut().unwrap();
    world.register_required_components::<TilemapSource, TilemapOccluderSource2d>();
    world.register_required_components_with::<TilemapSource, GridNav2d>(|| {
        GridNav2d::new(2, 1, 2., Vec2::new(0., -2.)).unwrap()
    });
    app.initialize_simulation().unwrap();
    let id = load_map(&mut app);
    let (_, player) = actors(app.world(), id);
    app.world_mut()
        .unwrap()
        .entity_mut(player)
        .insert((Transform::from_xy(72., 19.), Health(37)));
    until(&mut app, |world| {
        world.get::<Tilemap>(actors(world, id).0).is_some()
    });
    app
}

fn until(app: &mut App, ready: impl Fn(&World) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if ready(app.world()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{:?}",
            app.world().resource::<AssetStates>()
        );
        std::thread::park_timeout(Duration::from_millis(2));
    }
}

fn wait_for_rejection(app: &mut App, map: Entity) {
    let log = app.world().get::<TilemapMutationLog>(map).unwrap();
    let stamp = log.source().unwrap();
    until(app, |world| {
        assert_eq!(
            world
                .resource::<Assets<TileSetAsset>>()
                .slot_revision(stamp.1),
            stamp.2
        );
        matches!(
            world
                .resource::<AssetStates>()
                .state(stamp.1.id())
                .unwrap()
                .load_state(),
            LoadState::Failed { .. }
        )
    });
    assert_player(app.world());
}

fn verify(app: &mut App, x: i32, solid: bool) {
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let world = app.world();
    let (entity, _) = actors(world, main_id(world));
    let map = world.get::<Tilemap>(entity).unwrap();
    let log = world.get::<TilemapMutationLog>(entity).unwrap();
    assert_eq!(log, map.mutation_log());
    let stamp = log.source().unwrap();
    assert_eq!(
        stamp.2,
        world
            .resource::<Assets<TileSetAsset>>()
            .slot_revision(stamp.1)
    );
    let sprites = world.resource::<ExtractedSprites>().as_slice();
    assert_eq!(sprites.len(), 1);
    assert_eq!(sprites[0].entity, entity);
    assert!(
        matches!(sprites[0].kind, ExtractedSpriteKind::TilemapCell { coord, .. } if coord == TileCoord::new(x, -1))
    );
    let grid = world.get::<GridNav2d>(entity).unwrap();
    let physics = world.resource::<PhysicsWorld2d>();
    for i in 0..2 {
        assert_eq!(map.get_cell(TileCoord::new(i, -1)).is_some(), i == x);
        let blocked = solid && i == x;
        assert_eq!(log.snapshot().solid((i, -1)), blocked);
        assert_eq!(grid.is_walkable(GridCell::new(i as u32, 0), 1), !blocked);
        let ray = physics
            .cast_ray(
                Vec2::new(2. * i as f32 + 1., 1.),
                Vec2::NEG_Y,
                4.,
                Default::default(),
            )
            .unwrap();
        assert_eq!(ray.is_some(), blocked);
    }
    assert_eq!(
        world
            .get::<TilemapColliders2d>(entity)
            .unwrap()
            .entities()
            .len(),
        usize::from(solid)
    );
    let cache = world.get::<TilemapOccluder2d>(entity).unwrap();
    for _ in 0..2 {
        let rects = cache.capture(map, &GlobalTransform::IDENTITY);
        assert_eq!(rects.len(), usize::from(solid));
        if solid {
            assert_eq!(rects[0].min, Vec2::new(2. * x as f32, -2.));
        }
    }
    let r = log.revisions();
    assert_eq!(r.render_rev, r.edit_revision);
    assert_eq!(
        [r.lighting_rev, r.nav_rev, r.physics_rev],
        [r.logical_revision; 3]
    );
}

fn assert_player(world: &World) {
    let (_, player) = actors(world, main_id(world));
    assert_eq!(world.get::<Health>(player), Some(&Health(37)));
    assert_eq!(
        world.get::<Transform>(player).unwrap().xy(),
        Vec2::new(72., 19.)
    );
}

#[test]
fn tileset_refresh_and_failed_tsx_keep_live_entities_and_rebuild_all_consumers() {
    let dir = map_project(false);
    let mut app = start(dir.path());
    let id = main_id(app.world());
    let (entity, player) = actors(app.world(), id);
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(id, RefreshProductsOnly);
    verify(&mut app, 0, true);
    let log = app
        .world()
        .get::<TilemapMutationLog>(entity)
        .unwrap()
        .clone();
    for solid in [false, true] {
        let rev = log.revisions().logical_revision;
        write(dir.path(), "ground.tsx", tsx(solid));
        until(&mut app, |_| log.revisions().logical_revision > rev);
        assert_eq!(actors(app.world(), id), (entity, player));
        assert_player(app.world());
        verify(&mut app, 0, solid);
        if !solid {
            write(dir.path(), "ground.tsx", "<tileset");
            wait_for_rejection(&mut app, entity);
            verify(&mut app, 0, false);
        }
    }
}

#[test]
fn layout_replacements_restore_only_the_player_snapshot() {
    for ldtk in [false, true] {
        let dir = map_project(ldtk);
        let mut app = start(dir.path());
        verify(&mut app, 0, true);
        let id = main_id(app.world());
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneHotReloadCoordinator>()
            .set_preserver(id, PreservePlayer);
        for moved in [true, false] {
            let before = main_id(app.world());
            let (map, player) = actors(app.world(), before);
            if ldtk && moved {
                write(
                    dir.path(),
                    "level.ldtkl",
                    level(true).replace("level", "wrong-iid"),
                );
                wait_for_rejection(&mut app, map);
                assert_eq!(main_id(app.world()), before);
                verify(&mut app, 0, true);
            }
            if ldtk {
                write(dir.path(), "level.ldtkl", level(moved))
            } else {
                write(dir.path(), "stage.tmx", tmx(moved))
            }
            until(&mut app, |world| main_id(world) != before);
            assert!(app.world().get_entity(map).is_err());
            assert!(app.world().get_entity(player).is_err());
            assert_player(app.world());
            verify(&mut app, i32::from(moved), true);
        }
    }
}

#[test]
fn deferred_layout_waits_for_next_load_and_explicit_rebuild_discards_gameplay_state() {
    let dir = map_project(false);
    let mut app = start(dir.path());
    let id = main_id(app.world());
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(id, DeferUntilNextLoad);
    write(dir.path(), "stage.tmx", tmx(true));
    until(&mut app, |world| {
        world
            .resource::<SceneHotReloadCoordinator>()
            .pending_revision(id)
            .is_some()
    });
    assert_eq!(main_id(app.world()), id);
    assert_player(app.world());
    verify(&mut app, 0, true);
    let id = load_map(&mut app);
    app.update_with_delta(Duration::ZERO).unwrap();
    verify(&mut app, 1, true);
    let (_, player) = actors(app.world(), id);
    app.world_mut()
        .unwrap()
        .entity_mut(player)
        .insert(Health(1));
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(id, RebuildInstance);
    write(dir.path(), "stage.tmx", tmx(false));
    until(&mut app, |world| main_id(world) != id);
    let (_, player) = actors(app.world(), main_id(app.world()));
    assert!(app.world().get::<Health>(player).is_none());
    verify(&mut app, 0, true);
}

#[test]
fn aseprite_edit_resamples_the_running_player_without_replacing_the_scene() {
    use nara_sprite_anim::{SpriteAnimationSet, SpriteAnimator, SpriteFrameState};
    let dir = map_project(false);
    let id = "0193a100-1111-7000-8000-000000000004";
    let sheet = r#"{"frames":[{"filename":"idle","frame":{"x":0,"y":0,"w":2,"h":2},"duration":120}],
        "meta":{"image":"tiles.png","size":{"w":4,"h":2},"frameTags":[{"name":"idle","from":0,"to":0}]}}"#;
    asset(
        dir.path(),
        "player.aseprite.json",
        id,
        nara_asset::ASEPRITE_IMPORTER,
        sheet,
    );
    let mut app = start(dir.path());
    let scene = main_id(app.world());
    let (_, player) = actors(app.world(), scene);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(scene, RebuildInstance);
    let handle =
        nara_asset::load_asset_sync::<SpriteAnimationSet>(world, id.parse().unwrap()).unwrap();
    world
        .entity_mut(player)
        .insert(SpriteAnimator::new(handle, "idle"));
    app.update_with_delta(Duration::from_millis(20)).unwrap();
    let elapsed = app.world().get::<SpriteAnimator>(player).unwrap().elapsed();
    let frame = |world: &World| {
        world
            .get::<SpriteFrameState>(player)
            .unwrap()
            .region
            .unwrap()
            .min
            .x
    };
    assert_eq!(frame(app.world()), 0.);
    write(
        dir.path(),
        "player.aseprite.json",
        sheet.replace(r#""x":0"#, r#""x":2"#),
    );
    until(&mut app, |world| frame(world) == 0.5);
    assert_eq!(main_id(app.world()), scene);
    assert_eq!(
        app.world().get::<SpriteAnimator>(player).unwrap().elapsed(),
        elapsed
    );
    assert_player(app.world());
}
