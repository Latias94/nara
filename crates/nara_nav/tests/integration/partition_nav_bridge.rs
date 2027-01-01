#![cfg(all(feature = "scene-runtime", feature = "2d", feature = "3d"))]

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use glam::{Vec2, Vec3};
use nara_app::{App, FixedTime};
use nara_asset::{
    AssetAppExt, AssetPlugin, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::Messages;
use nara_nav::{
    GlobalGridCell, GridPathOptions, NavChunkCoord2d, NavMesh3dAsset, NavMeshTile3d, NavTileConfig,
    NavTileCoord, PartitionNav2dBridgePlugin, PartitionNav2dBridgeState, PartitionNav2dProvider,
    PartitionNav3dBridgePlugin, PartitionNav3dBridgeState, PartitionNav3dProvider,
    PartitionedGridNav2d, TiledNavMesh3d,
};
use nara_scene::{
    ComponentRegistryPlugin, RegionId, SceneActivationGate, SceneActivationKey,
    SceneChunkLifecycleEvent, SceneChunkLifecyclePhase, SceneInstanceId, SceneLoadState,
    SceneManager, ScenePlugin, spatial::SpatialPlugin,
};

// BLAKE3("nara.nscn.schema-set.v1\0")[..16] — exact digest for a 0-column cooked NSCN v1 scene.
const EMPTY_SCHEMA_DIGEST: [u8; 16] = [
    0xb6, 0x82, 0x47, 0x2c, 0xe1, 0xe7, 0x0b, 0x28, 0x89, 0x6e, 0xe6, 0xf7, 0x62, 0x15, 0xf6, 0xbe,
];

fn asset_id(tag: u8) -> AssetId {
    format!("0193fb00-1111-7000-8000-0000000000{tag:02x}")
        .parse()
        .unwrap()
}

fn entity_uuid(tag: u8, slot: u8) -> EntityUuid {
    format!("0193fb00-2222-7000-8000-00000000{tag:02x}{slot:02x}")
        .parse()
        .unwrap()
}

fn minimal_cooked_scene(entities: &[EntityUuid]) -> Vec<u8> {
    let mut sorted = entities.to_vec();
    sorted.sort();
    // Compute exact schema digest? Wait: validate via CookedScene::parse!
    // Use empty scene bytes with 0 columns and N entity rows (valid NSCN v1).
    let mut out = Vec::new();
    out.extend_from_slice(b"NSCN");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // 0 columns
    out.extend_from_slice(&EMPTY_SCHEMA_DIGEST);
    out.extend_from_slice(&0u32.to_le_bytes()); // immediate deps
    out.extend_from_slice(&0u32.to_le_bytes()); // deferred deps
    for uuid in sorted {
        out.extend_from_slice(uuid.as_uuid().as_bytes());
        out.extend_from_slice(&(-1i32).to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes()); // animation scopes
    out.extend_from_slice(&0u32.to_le_bytes()); // animation players
    out
}

fn scene_source(entries: &[(AssetId, &[EntityUuid])]) -> RuntimeAssetSource {
    let payloads: Vec<(AssetId, Vec<u8>)> = entries
        .iter()
        .map(|&(id, uuids)| (id, minimal_cooked_scene(uuids)))
        .collect();
    let inputs: Vec<_> = payloads
        .iter()
        .map(|(id, bytes)| NpakInput::new(*id, NpakEntryKind::Scene, bytes, NpakCompression::None))
        .collect();
    RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap(),
    ))
}

fn flat_nav_tile(config: NavTileConfig, coord: NavTileCoord) -> NavMeshTile3d {
    let bounds = config.tile_bounds(coord).unwrap();
    let min = bounds.min;
    let max = bounds.max;
    let mesh = NavMesh3dAsset::new(
        vec![
            Vec3::new(min.x, 0.0, min.y),
            Vec3::new(max.x, 0.0, min.y),
            Vec3::new(max.x, 0.0, max.y),
            Vec3::new(min.x, 0.0, max.y),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let mut grid = TiledNavMesh3d::from_mesh(config, &mesh).unwrap();
    grid.remove_tile(coord).expect("tile at coord")
}

#[cfg(feature = "2d")]
#[test]
fn nav2d_bridge_mounts_on_pre_publish_unmounts_before_despawn_and_guards_stale_generations() {
    let scene_a = asset_id(1);
    let collider_uuid = entity_uuid(1, 1);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let coord_a = NavChunkCoord2d::new(0, 0);

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PartitionNav2dBridgePlugin,
    ))
    .unwrap();
    app.set_asset_source(scene_source(&[(scene_a, &[collider_uuid])]))
        .unwrap();
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(PartitionedGridNav2d::new(8, 8, 1.0, Vec2::ZERO).unwrap());
        nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_a).unwrap();
    }

    // 1. Load under deterministic App::step_fixed ONLY!
    let inst1 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    let gen1 = app
        .world()
        .resource::<SceneManager>()
        .generation(inst1)
        .unwrap();

    // Fixed tick 1: SceneManager enters PendingPublish, emits PrePublish -> Nav2dBridge mounts chunk & acks!
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst1),
        Some(&SceneLoadState::PendingPublish),
        "chunk must pause in PendingPublish until SceneActivationGate ack is consumed"
    );
    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .is_chunk_resident(coord_a),
        "Nav2dBridge must mount chunk on PrePublish before Ready"
    );

    // Fixed tick 2: SceneManager sees ack -> commits atomically -> Ready!
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst1),
        Some(&SceneLoadState::Ready)
    );
    let collider_entity = app
        .world()
        .resource::<SceneManager>()
        .entities(inst1)
        .unwrap()[&collider_uuid];
    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .find_path_astar(
                GlobalGridCell::new(0, 0),
                GlobalGridCell::new(7, 7),
                GridPathOptions::default(),
            )
            .is_some()
    );

    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .dirty_chunks()
            .is_empty()
    );

    // 2. Unload: Retiring must unmount nav chunk STRICTLY BEFORE static collider despawns!
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst1);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    {
        let world = app.world();
        assert!(
            !world
                .resource::<PartitionedGridNav2d>()
                .is_chunk_resident(coord_a),
            "Nav2dBridge must unmount chunk on Retiring"
        );
        assert!(
            world.get_entity(collider_entity).is_ok(),
            "static collider entity MUST still be alive when Nav2dBridge unmounts on Retiring!"
        );
        assert!(
            world
                .resource::<SceneManager>()
                .state(inst1)
                .is_some_and(SceneLoadState::is_retiring)
        );
    }

    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .dirty_chunks()
            .is_empty()
    );

    // Next fixed tick: SceneManager consumes retire ack and despawns static collider!
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(app.world().get_entity(collider_entity).is_err());
    assert_eq!(app.world().resource::<SceneManager>().state(inst1), None);

    // Gameplay edits must remain dirty across unrelated owner publications.
    let gameplay_dirty = {
        let mut nav = app
            .world_mut()
            .unwrap()
            .resource_mut::<PartitionedGridNav2d>();
        nav.mount_open_chunk(NavChunkCoord2d::new(-1, 0)).unwrap();
        nav.clear_dirty_chunks();
        assert!(nav.set_blocked(GlobalGridCell::new(-1, 0), true));
        nav.dirty_chunks().clone()
    };
    assert!(!gameplay_dirty.is_empty());
    // 3. Reload generation 2 at same RegionId and inject a stale Retiring event from (inst1, gen1)!
    let inst2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    let gen2 = app
        .world()
        .resource::<SceneManager>()
        .generation(inst2)
        .unwrap();
    assert!(gen2 > gen1);
    for _ in 0..3 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst2),
        Some(&SceneLoadState::Ready)
    );
    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .is_chunk_resident(coord_a)
    );

    assert_eq!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .dirty_chunks(),
        &gameplay_dirty
    );
    // Inject stale Retiring for (inst1, gen1) -> MUST NOT evict generation 2!
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
        .write(SceneChunkLifecycleEvent {
            region: region_a,
            instance: inst1,
            generation: gen1,
            phase: SceneChunkLifecyclePhase::Retiring,
        });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .is_chunk_resident(coord_a),
        "stale Retiring from generation 1 must NEVER evict generation 2!"
    );
    assert!(
        app.world()
            .resource::<PartitionNav2dBridgeState>()
            .stale_retire_ignored()
            >= 1
    );

    // 4. Cancelled mid-PendingPublish releases pre-mounted nav chunk cleanly!
    let scene_b = asset_id(2);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let coord_b = NavChunkCoord2d::new(1, 0);
    app.set_asset_source(scene_source(&[
        (scene_a, &[collider_uuid]),
        (scene_b, &[entity_uuid(2, 1)]),
    ]))
    .unwrap();
    {
        let world = app.world_mut().unwrap();
        nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_b).unwrap();
        // Hold region B in PendingPublish with a second custom gate participant so we can cancel it!
        world
            .resource_mut::<SceneActivationGate>()
            .register_publish_participant("custom.blocker");
    }
    let inst_b = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .is_chunk_resident(coord_b)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst_b);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !app.world()
            .resource::<PartitionedGridNav2d>()
            .is_chunk_resident(coord_b),
        "cancelling region B during PendingPublish must release pre-mounted nav chunk"
    );
    assert!(
        app.world()
            .resource::<PartitionNav2dBridgeState>()
            .released_on_abort()
            >= 1
    );
    let _ = (
        std::any::type_name::<PartitionNav2dProvider>(),
        SceneActivationKey::new(region_a, inst1, gen1),
    );
}

#[cfg(feature = "3d")]
#[test]
fn nav3d_bridge_mounts_tiles_on_pre_publish_unmounts_before_despawn_and_advances_in_step_fixed() {
    let scene_a = asset_id(5);
    let collider_uuid = entity_uuid(5, 1);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let tile_coord = NavTileCoord::new(0, 0);
    let config = NavTileConfig::default();

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PartitionNav3dBridgePlugin,
    ))
    .unwrap();
    app.set_asset_source(scene_source(&[(scene_a, &[collider_uuid])]))
        .unwrap();
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(TiledNavMesh3d::new(config).unwrap());
        world
            .resource_mut::<PartitionNav3dProvider>()
            .set_builder(move |_, region| {
                let coord = NavTileCoord::new(region.x, region.z);
                Ok(vec![(coord, flat_nav_tile(config, coord))])
            });
        nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_a).unwrap();
    }

    // Drive via deterministic App::step_fixed ONLY!
    let inst1 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    let gen1 = app
        .world()
        .resource::<SceneManager>()
        .generation(inst1)
        .unwrap();

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst1),
        Some(&SceneLoadState::PendingPublish)
    );
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(tile_coord)
            .is_some()
    );

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst1),
        Some(&SceneLoadState::Ready)
    );
    let collider_entity = app
        .world()
        .resource::<SceneManager>()
        .entities(inst1)
        .unwrap()[&collider_uuid];

    // Retiring unmounts 3D nav tile strictly BEFORE static collider despawns!
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(inst1);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(tile_coord)
            .is_none(),
        "Nav3dBridge must unmount tile on Retiring"
    );
    assert!(
        app.world().get_entity(collider_entity).is_ok(),
        "static collider MUST still be alive while Nav3dBridge unmounts on Retiring"
    );

    // Next fixed step despawns the collider cleanly.
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(app.world().get_entity(collider_entity).is_err());

    // Reload generation 2 and verify stale Retiring from gen 1 never evicts gen 2's tile!
    let inst2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.world().resource::<SceneManager>().state(inst2) != Some(&SceneLoadState::Ready) {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(Instant::now() < deadline);
    }
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(tile_coord)
            .is_some()
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
        .write(SceneChunkLifecycleEvent {
            region: region_a,
            instance: inst1,
            generation: gen1,
            phase: SceneChunkLifecyclePhase::Retiring,
        });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(tile_coord)
            .is_some(),
        "stale Retiring from gen 1 must NEVER evict gen 2's 3D nav tile"
    );
    assert!(
        app.world()
            .resource::<PartitionNav3dBridgeState>()
            .stale_retire_ignored()
            >= 1
    );
}

#[cfg(feature = "3d")]
#[test]
fn nav3d_bridge_batch_rollback_restores_previous_tiles_and_superseded_pre_publish_prunes_stale_tiles()
 {
    let scene_a = asset_id(8);
    let scene_b = asset_id(9);
    let region_a = RegionId::new(scene_a, [0, 0, 0]);
    let region_b = RegionId::new(scene_b, [1, 0, 0]);
    let coord_0 = NavTileCoord::new(0, 0);
    let coord_1 = NavTileCoord::new(1, 0);
    let config = NavTileConfig::default();

    let tile_at_height = |coord: NavTileCoord, y: f32| {
        let bounds = config.tile_bounds(coord).unwrap();
        let min = bounds.min;
        let max = bounds.max;
        let mesh = NavMesh3dAsset::new(
            vec![
                Vec3::new(min.x, y, min.y),
                Vec3::new(max.x, y, min.y),
                Vec3::new(max.x, y, max.y),
                Vec3::new(min.x, y, max.y),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap();
        let mut grid = TiledNavMesh3d::from_mesh(config, &mesh).unwrap();
        grid.remove_tile(coord).expect("tile at coord")
    };

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PartitionNav3dBridgePlugin,
    ))
    .unwrap();
    app.set_asset_source(scene_source(&[
        (scene_a, &[entity_uuid(8, 1)]),
        (scene_b, &[entity_uuid(9, 1)]),
    ]))
    .unwrap();
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(TiledNavMesh3d::new(config).unwrap());
        world
            .resource_mut::<PartitionNav3dProvider>()
            .register_tiles(
                region_a,
                vec![
                    (coord_0, tile_at_height(coord_0, 0.0)),
                    (coord_1, tile_at_height(coord_1, 0.0)),
                ],
            );
        nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_a).unwrap();
        nara_asset::load_asset_sync::<nara_scene::SceneAsset>(world, scene_b).unwrap();
    }

    // 1. Mount region A with two tiles [coord_0, coord_1] at y=0.
    let inst_a = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_a);
    for _ in 0..3 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst_a),
        Some(&SceneLoadState::Ready)
    );
    let orig_y = app
        .world()
        .resource::<TiledNavMesh3d>()
        .tile(coord_0)
        .unwrap()
        .mesh()
        .vertices()[0]
        .y;
    assert!((orig_y - 0.0).abs() < 1e-4);

    // 2. Register a failing batch on region B that overwrites coord_0 (y=5.0) and then fails
    //    on coord_1 with an out-of-bounds tile (using coord_0's local geometry in coord_1!).
    let bad_tile_for_coord_1 = {
        let out_of_bounds_mesh = NavMesh3dAsset::new(
            vec![
                Vec3::new(999.0, 0.0, 999.0),
                Vec3::new(1005.0, 0.0, 999.0),
                Vec3::new(1005.0, 0.0, 1005.0),
            ],
            vec![[0, 1, 2]],
        )
        .unwrap();
        NavMeshTile3d::new(out_of_bounds_mesh)
    };
    app.world_mut()
        .unwrap()
        .resource_mut::<PartitionNav3dProvider>()
        .register_tiles(
            region_b,
            vec![
                (coord_0, tile_at_height(coord_0, 5.0)),
                (coord_1, bad_tile_for_coord_1),
            ],
        );

    let inst_b = app
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .load_region_scene(region_b);
    for _ in 0..3 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert!(
        app.world()
            .resource::<SceneManager>()
            .state(inst_b)
            .is_some_and(SceneLoadState::is_failed),
        "region B must fail after invalid batch insert aborts SceneActivationGate"
    );
    // Previously resident tile at coord_0 MUST be restored (y=0.0), NOT destroyed!
    let restored_tile = app
        .world()
        .resource::<TiledNavMesh3d>()
        .tile(coord_0)
        .expect("batch rollback must restore previously resident tile at coord_0");
    assert!(
        (restored_tile.mesh().vertices()[0].y - 0.0).abs() < 1e-4,
        "restored tile must match original y=0.0, got {}",
        restored_tile.mesh().vertices()[0].y
    );

    // 3. Superseded PrePublish for already-tracked region_a with only [coord_0] must unmount coord_1!
    let fake_inst_2 = SceneInstanceId::from_raw(900);
    app.world_mut()
        .unwrap()
        .resource_mut::<PartitionNav3dProvider>()
        .register_tiles(region_a, vec![(coord_0, tile_at_height(coord_0, 2.0))]);
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
        .write(SceneChunkLifecycleEvent {
            region: region_a,
            instance: fake_inst_2,
            generation: 2,
            phase: SceneChunkLifecyclePhase::PrePublish,
        });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    {
        let world = app.world();
        let nav = world.resource::<TiledNavMesh3d>();
        let state = world.resource::<PartitionNav3dBridgeState>();
        assert!(
            nav.tile(coord_1).is_none(),
            "superseded PrePublish must unmount old tile coord_1 not re-owned by generation 2"
        );
        assert_eq!(state.owner_of_tile(coord_1), None);
        assert_eq!(state.owner_of_region(region_a), Some((fake_inst_2, 2)));
        assert_eq!(
            state.owner_of_tile(coord_0),
            Some((region_a, fake_inst_2, 2))
        );
    }

    // 4. Superseded PrePublish for region_a with empty tile list must unmount coord_0 AND clear owner!
    let fake_inst_3 = SceneInstanceId::from_raw(901);
    app.world_mut()
        .unwrap()
        .resource_mut::<PartitionNav3dProvider>()
        .register_tiles(region_a, Vec::new());
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
        .write(SceneChunkLifecycleEvent {
            region: region_a,
            instance: fake_inst_3,
            generation: 3,
            phase: SceneChunkLifecyclePhase::PrePublish,
        });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    {
        let world = app.world();
        let nav = world.resource::<TiledNavMesh3d>();
        let state = world.resource::<PartitionNav3dBridgeState>();
        assert!(
            nav.tile(coord_0).is_none(),
            "empty superseded PrePublish must unmount coord_0"
        );
        assert_eq!(state.owner_of_tile(coord_0), None);
        assert_eq!(
            state.owner_of_region(region_a),
            None,
            "empty superseded PrePublish must clear active_owners[region_a]"
        );
    }
}

#[test]
fn terminal_activations_never_displace_an_occupant_and_failed_retirement_retries() {
    use SceneChunkLifecyclePhase::*;
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PartitionNav2dBridgePlugin,
        PartitionNav3dBridgePlugin,
    ))
    .unwrap();
    let first = SceneActivationKey::new(
        RegionId::new(asset_id(11), [0, 0, 0]),
        SceneInstanceId::from_raw(700),
        1,
    );
    let second = SceneActivationKey::new(
        RegionId::new(asset_id(12), [0, 0, 0]),
        SceneInstanceId::from_raw(701),
        1,
    );
    let coord = NavTileCoord::new(0, 0);
    let chunk = NavChunkCoord2d::new(0, 0);
    let config = NavTileConfig::default();
    let write = |app: &mut App, k: SceneActivationKey, phase| {
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
            .write(SceneChunkLifecycleEvent {
                region: k.region,
                instance: k.instance,
                generation: k.generation,
                phase,
            });
    };
    let provide = |app: &mut App, k: SceneActivationKey| {
        app.world_mut()
            .unwrap()
            .resource_mut::<PartitionNav3dProvider>()
            .register_tiles(k.region, vec![(coord, flat_nav_tile(config, coord))])
    };
    let check = |app: &App, k: SceneActivationKey| {
        let owner = Some((k.region, k.instance, k.generation));
        assert_eq!(
            app.world()
                .resource::<PartitionNav2dBridgeState>()
                .owner_of_coord(chunk),
            owner
        );
        assert_eq!(
            app.world()
                .resource::<PartitionNav3dBridgeState>()
                .owner_of_tile(coord),
            owner
        );
    };
    app.insert_resource(PartitionedGridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap())
        .unwrap();
    app.insert_resource(TiledNavMesh3d::default()).unwrap();
    provide(&mut app, first);
    write(&mut app, first, PrePublish);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    check(&app, first);
    for (i, terminal) in [None, Some(Failed), Some(Cancelled)]
        .into_iter()
        .enumerate()
    {
        let replacement =
            SceneActivationKey::new(second.region, SceneInstanceId::from_raw(710 + i as u64), 1);
        provide(&mut app, replacement);
        let mut gate = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>();
        assert!(gate.prepare_publish(replacement));
        gate.abort(replacement);
        if terminal.is_some() {
            gate.cancel_publish(replacement);
        }
        write(&mut app, replacement, PrePublish);
        if let Some(phase) = terminal {
            write(&mut app, replacement, phase);
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        check(&app, first);
    }
    // A queued activation loses its barrier while another stage owns the writer.
    // Neither gate will have an abort flag or a terminal message on the next pass.
    let staged = SceneActivationKey::new(first.region, SceneInstanceId::from_raw(730), 2);
    let queued = SceneActivationKey::new(second.region, SceneInstanceId::from_raw(731), 1);
    for k in [staged, queued] {
        provide(&mut app, k);
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<SceneActivationGate>()
                .prepare_publish(k)
        );
        write(&mut app, k, PrePublish);
    }
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    check(&app, first);
    for k in [staged, queued] {
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>()
            .cancel_publish(k);
    }
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    check(&app, first);
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .provisional_view()
            .is_none()
    );
    provide(&mut app, second);
    write(&mut app, second, PrePublish);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    check(&app, second);
    assert_eq!(
        app.world()
            .resource::<PartitionNav3dBridgeState>()
            .owner_of_region(first.region),
        None
    );
    assert_eq!(
        app.world()
            .resource::<PartitionNav2dBridgeState>()
            .owner_of_region(first.region),
        None
    );
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource_mut::<SceneActivationGate>()
            .prepare_retire(second)
    );
    let owner = world
        .resource::<TiledNavMesh3d>()
        .view()
        .tile_owner(coord.into())
        .unwrap();
    world
        .resource_mut::<TiledNavMesh3d>()
        .prepare_batch([(coord, flat_nav_tile(config, coord))], owner)
        .unwrap();
    write(&mut app, second, Retiring);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !app.world()
            .resource::<SceneActivationGate>()
            .is_retire_acked(second)
    );
    assert!(
        app.world()
            .resource::<PartitionNav3dBridgeState>()
            .owner_of_tile(coord)
            .is_some()
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .decide_batch(false)
        .unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<SceneActivationGate>()
            .is_retire_acked(second)
    );
    assert!(
        app.world()
            .resource::<PartitionNav3dBridgeState>()
            .owner_of_tile(coord)
            .is_none()
    );
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(coord)
            .is_none()
    );
}

fn bridge_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        PartitionNav2dBridgePlugin,
        PartitionNav3dBridgePlugin,
    ))
    .unwrap();
    app.insert_resource(PartitionedGridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap())
        .unwrap();
    app.insert_resource(TiledNavMesh3d::default()).unwrap();
    app
}
fn emit(app: &mut App, k: SceneActivationKey, phase: SceneChunkLifecyclePhase) {
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SceneChunkLifecycleEvent>>()
        .write(SceneChunkLifecycleEvent {
            region: k.region,
            instance: k.instance,
            generation: k.generation,
            phase,
        });
}
fn visit(x: i32, generation: u64) -> SceneActivationKey {
    SceneActivationKey::new(
        RegionId::new(asset_id(17), [x, 0, 0]),
        SceneInstanceId::from_raw(100 + generation + x as u64 * 10),
        generation,
    )
}
#[test]
fn newer_terminal_does_not_consume_an_older_waiters_publish_barrier() {
    use SceneChunkLifecyclePhase::*;
    for phase in [Cancelled, Failed] {
        let mut app = bridge_app();
        let blocker = visit(1, 1);
        let first = visit(0, 1);
        let newer = visit(0, 2);
        for k in [blocker, first] {
            assert!(
                app.world_mut()
                    .unwrap()
                    .resource_mut::<SceneActivationGate>()
                    .prepare_publish(k)
            );
            emit(&mut app, k, PrePublish);
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            !app.world()
                .resource::<SceneActivationGate>()
                .is_publish_acked(first)
        );
        emit(&mut app, newer, phase);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>()
            .cancel_publish(blocker);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<SceneActivationGate>()
                .commit_publish(first)
        );
        emit(&mut app, first, Ready);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            app.world()
                .resource::<PartitionedGridNav2d>()
                .chunk(Default::default())
                .is_some()
        );
        let stale = visit(0, 0);
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>()
            .prepare_publish(stale);
        emit(&mut app, stale, PrePublish);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            app.world()
                .resource::<SceneActivationGate>()
                .is_aborted(stale)
        );
    }
}
#[test]
fn cancellation_before_first_read_reaches_both_participants_once() {
    let mut app = bridge_app();
    let k = visit(0, 1);
    let coord = NavTileCoord::new(0, 0);
    app.world_mut()
        .unwrap()
        .resource_mut::<PartitionNav3dProvider>()
        .register_tiles(
            k.region,
            vec![(coord, flat_nav_tile(Default::default(), coord))],
        );
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneActivationGate>()
        .prepare_publish(k);
    emit(&mut app, k, SceneChunkLifecyclePhase::PrePublish);
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneActivationGate>()
        .cancel_publish(k);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .resident_chunk_count(),
        0
    );
    assert!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile(coord)
            .is_none()
    );
    for p in [
        "nara.nav.partition-bridge-2d",
        "nara.nav.partition-bridge-3d",
    ] {
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<SceneActivationGate>()
                .take_cancelled_publishes(p)
                .is_empty()
        );
    }
}
#[test]
fn retiring_or_remapping_a_region_preserves_public_chunk_replacements() {
    use SceneChunkLifecyclePhase::*;
    for remap in [false, true] {
        let mut app = bridge_app();
        let old = visit(0, 1);
        let c = NavChunkCoord2d::default();
        emit(&mut app, old, PrePublish);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world_mut().unwrap();
        if remap {
            let grid = nara_nav::GridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap();
            world
                .resource_mut::<PartitionedGridNav2d>()
                .mount_chunk(c, grid)
                .unwrap();
            world
                .resource_mut::<nara_nav::PartitionNav2dProvider>()
                .set_region_mapper(|_| NavChunkCoord2d::new(1, 0));
            emit(&mut app, visit(0, 2), PrePublish);
        } else {
            world
                .resource_mut::<PartitionedGridNav2d>()
                .mount_open_chunk(c)
                .unwrap();
            emit(&mut app, old, Retiring);
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            app.world()
                .resource::<PartitionedGridNav2d>()
                .chunk(c)
                .is_some()
        );
        assert_eq!(
            app.world()
                .resource::<PartitionNav2dBridgeState>()
                .owner_of_coord(c),
            None
        );
    }
}

#[test]
fn immediate_retry_releases_previous_stage_and_reacks_both_bridges() {
    use SceneChunkLifecyclePhase::*;
    for (staged, poll_between) in [(false, false), (true, false), (true, true)] {
        let mut app = bridge_app();
        let k = visit(0, 1);
        let coord = NavTileCoord::new(0, 0);
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PartitionNav3dProvider>()
            .set_builder(move |_, _| Ok(vec![(coord, flat_nav_tile(Default::default(), coord))]));
        assert!(
            world
                .resource_mut::<SceneActivationGate>()
                .prepare_publish(k)
        );
        emit(&mut app, k, PrePublish);
        if staged {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let mut gate = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>();
        gate.abort(k);
        if poll_between {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let mut gate = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>();
        assert!(gate.prepare_publish(k));
        assert!(!gate.is_publish_acked(k));
        emit(&mut app, k, PrePublish);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<SceneActivationGate>()
                .commit_publish(k)
        );
        emit(&mut app, k, Ready);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        let grid = world.resource::<PartitionNav2dBridgeState>();
        let mesh = world.resource::<PartitionNav3dBridgeState>();
        assert_eq!(grid.released_on_abort(), u64::from(staged));
        assert_eq!(mesh.released_on_abort(), u64::from(staged));
        assert_eq!(
            grid.owner_of_region(k.region),
            Some((k.instance, k.generation))
        );
        assert_eq!(
            mesh.owner_of_region(k.region),
            Some((k.instance, k.generation))
        );
    }
}

#[test]
fn grid_bridge_reconciles_only_open_edges_and_retires_fully_blocked_residents() {
    use SceneChunkLifecyclePhase::*;
    use nara_nav::hodox_grid::{CornerCutting, GridProjection, GridTopology, verim::DVec2};
    use nara_nav::{GridCell, GridNav2d, PartitionNav2dProvider, hodox::identity::TileCoord};
    for width in [2, 3] {
        let mut app = bridge_app();
        let origin = DVec2::splat(0.5 + 2f64.powi(-28));
        let topology = GridTopology::Square8 {
            corner_cutting: CornerCutting::Never,
        };
        app.insert_resource(
            PartitionedGridNav2d::with_projection(
                width,
                2,
                topology,
                GridProjection::Orthogonal {
                    origin,
                    cell_size: DVec2::splat(1.),
                },
            )
            .unwrap(),
        )
        .unwrap();
        let left = visit(0, 1);
        emit(&mut app, left, PrePublish);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        for generation in 1..=3 {
            let k = visit(1, generation);
            let mut grid = GridNav2d::new(width, 2, 1., Vec2::ZERO).unwrap();
            if generation == 1 {
                grid.set_blocked(GridCell::default(), true);
            }
            if generation == 2 {
                grid.set_rect_blocked(GridCell::default(), GridCell::new(width - 1, 1), true);
            }
            app.world_mut()
                .unwrap()
                .resource_mut::<PartitionNav2dProvider>()
                .register_chunk(k.region, grid);
            emit(&mut app, k, PrePublish);
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let view = app.world().resource::<PartitionNav2dBridgeState>().view();
            assert_eq!(view.seams().len(), [1, 0, 2][generation as usize - 1]);
            let tile = view.tile(TileCoord(1, 0));
            assert_eq!(tile.is_none(), generation == 2);
            if let Some(tile) = tile {
                assert!(
                    tile.vertices()
                        .iter()
                        .any(|v| v.x == origin.x + f64::from(width))
                );
                for t in tile.triangles() {
                    let [a, b, c] = t.map(|i| tile.vertices()[i as usize]);
                    let point = (a + b + c) / 3. - origin;
                    assert!(point.x >= width as f64 && point.x < 2. * width as f64);
                    assert!(generation != 1 || point.x >= width as f64 + 1. || point.y >= 1.);
                }
            }
            assert!(
                app.world()
                    .resource::<PartitionedGridNav2d>()
                    .is_chunk_resident(NavChunkCoord2d::new(1, 0))
            );
            if generation == 2 {
                emit(&mut app, k, Retiring);
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
                assert!(
                    !app.world()
                        .resource::<PartitionedGridNav2d>()
                        .is_chunk_resident(NavChunkCoord2d::new(1, 0))
                );
            }
        }
    }
}

#[test]
fn abort_after_losing_host_grids_allows_the_next_activation() {
    use SceneChunkLifecyclePhase::*;
    let mut app = bridge_app();
    let old = visit(0, 1);
    let next = visit(0, 2);
    let coord = NavTileCoord::new(0, 0);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PartitionNav3dProvider>()
        .set_builder(move |_, _| Ok(vec![(coord, flat_nav_tile(Default::default(), coord))]));
    assert!(
        world
            .resource_mut::<SceneActivationGate>()
            .prepare_publish(old)
    );
    emit(&mut app, old, PrePublish);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<SceneActivationGate>()
            .is_publish_acked(old)
    );
    world.remove_resource::<PartitionedGridNav2d>();
    world.insert_resource(TiledNavMesh3d::default());
    world
        .resource_mut::<SceneActivationGate>()
        .cancel_publish(old);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world
            .resource::<PartitionNav2dBridgeState>()
            .released_on_abort(),
        1
    );
    assert_eq!(
        world
            .resource::<PartitionNav3dBridgeState>()
            .released_on_abort(),
        1
    );
    world.insert_resource(PartitionedGridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap());
    emit(&mut app, next, PrePublish);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let owner = Some((next.instance, next.generation));
    assert_eq!(
        app.world()
            .resource::<PartitionNav2dBridgeState>()
            .owner_of_region(next.region),
        owner
    );
    assert_eq!(
        app.world()
            .resource::<PartitionNav3dBridgeState>()
            .owner_of_region(next.region),
        owner
    );
}

#[test]
fn failed_validation_keeps_one_shot_products_for_retry() {
    let mut app = bridge_app();
    let k = visit(0, 1);
    let coord = NavTileCoord::new(0, 0);
    let world = app.world_mut().unwrap();
    let mut provider = world.resource_mut::<PartitionNav2dProvider>();
    provider.set_auto_mount_open_chunks(false);
    provider.register_chunk(
        k.region,
        nara_nav::GridNav2d::new(3, 3, 1., Vec2::ZERO).unwrap(),
    );
    world
        .resource_mut::<PartitionNav3dProvider>()
        .register_tiles(
            k.region,
            vec![(coord, flat_nav_tile(Default::default(), coord))],
        );
    world.insert_resource(
        TiledNavMesh3d::new(NavTileConfig {
            tile_size: 4.,
            ..Default::default()
        })
        .unwrap(),
    );
    emit(&mut app, k, SceneChunkLifecyclePhase::PrePublish);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world
            .resource::<PartitionedGridNav2d>()
            .resident_chunk_count(),
        0
    );
    assert_eq!(world.resource::<TiledNavMesh3d>().tile_count(), 0);
    world.insert_resource(PartitionedGridNav2d::new(3, 3, 1., Vec2::ZERO).unwrap());
    world.insert_resource(TiledNavMesh3d::default());
    emit(&mut app, k, SceneChunkLifecyclePhase::PrePublish);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<PartitionedGridNav2d>()
            .resident_chunk_count(),
        1
    );
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 1);
}
