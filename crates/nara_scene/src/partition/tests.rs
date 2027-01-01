use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nara_asset::{
    AssetAppExt, AssetPlugin, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
    load_asset_sync,
};
use nara_core::IVec3;
use nara_reflect::ComponentRegistryPlugin;

use super::*;
use crate::cooked::wire;
use crate::spatial::{SpatialPlugin, Transform};
use crate::{
    SceneAsset, ScenePlugin, WorldPartitionBounds3d, WorldPartitionCell, WorldPartitionCellSource,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        WorldPartitionPlugin,
    ))
    .unwrap();
    app
}

fn grid_with_cell(x: i32) -> WorldPartitionGrid {
    WorldPartitionGrid {
        cells: vec![WorldPartitionCell {
            hlod_scene: None,
            coord: [x, 0, 0],
            scene: "0193f100-2222-7000-8000-000000000001".parse().unwrap(),
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    }
}

fn empty_scene_archive(scenes: &[AssetId]) -> Arc<NpakArchive> {
    let mut bytes = wire::MAGIC.to_vec();
    bytes.extend(wire::VERSION.to_le_bytes());
    bytes.extend([0; 10]); // Header flags and the entity and column counts.
    bytes.extend(wire::schema_digest([]));
    bytes.extend([0; 16]); // Immediate/deferred dependencies and animation bindings.
    let entries: Vec<_> = scenes
        .iter()
        .map(|&scene| NpakInput::new(scene, NpakEntryKind::Scene, &bytes, NpakCompression::None))
        .collect();
    Arc::new(NpakArchive::from_bytes(encode_npak(&entries).unwrap()).unwrap())
}

fn run_grid_switch(mixed: bool, start_near: bool) {
    let mut app = app();
    app.world_mut().unwrap().spawn(StreamingSource3d::default());
    for (frame, near) in [start_near, !start_near, start_near]
        .into_iter()
        .enumerate()
    {
        app.insert_resource(WorldPartitionGrid {
            max_concurrent_preloads: usize::from(frame == 2),
            max_activations_per_frame: 0,
            ..grid_with_cell(if near { 0 } else { 50 })
        })
        .unwrap();
        if mixed && frame == 1 {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        } else {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.index_build_count, frame + 1);
        assert_eq!(state.index_cell_comparisons, frame);
        assert_eq!(state.demand.desired.len(), usize::from(near));
        assert_eq!(
            state.preload_count(),
            usize::from(frame == 2 && near),
            "mixed={mixed}, frame={frame}, near={near}"
        );
    }
}

#[test]
fn control_display_only() {
    run_grid_switch(false, true);
    run_grid_switch(false, false);
}

#[test]
fn display_exact_display_near_again() {
    run_grid_switch(true, true);
}

#[test]
fn display_exact_display_far_again() {
    run_grid_switch(true, false);
}

#[test]
fn mixed_drives_back_to_near_with_default_budgets() {
    let mut app = app();
    app.world_mut().unwrap().spawn(StreamingSource3d::default());
    app.insert_resource(grid_with_cell(0)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        1
    );

    app.insert_resource(grid_with_cell(50)).unwrap();
    for _ in 0..2 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        0
    );

    app.insert_resource(grid_with_cell(0)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        1
    );
}

#[test]
fn a_fresh_state_sees_the_unchanged_grid() {
    let mut app = app();
    app.insert_resource(grid_with_cell(0)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    app.insert_resource(WorldPartitionState::default()).unwrap();
    app.world_mut().unwrap().spawn(StreamingSource3d::default());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        1
    );
}

#[test]
fn moving_state_rebuilds_the_index_when_grid_ticks_match() {
    let mut first = app();
    let mut second = app();
    let mut grid = grid_with_cell(50);
    grid.cells.push(grid_with_cell(0).cells[0]);
    grid.max_concurrent_preloads = 0;
    let first_scene = grid.cells[1].scene;
    first.insert_resource(grid).unwrap();
    first
        .world_mut()
        .unwrap()
        .spawn(StreamingSource3d::default());

    let second_scene = "0193f100-2222-7000-8000-000000000002".parse().unwrap();
    let mut grid = grid_with_cell(0);
    grid.cells[0].scene = second_scene;
    grid.max_concurrent_preloads = 0;
    second.insert_resource(grid).unwrap();
    second.world_mut().unwrap().spawn((
        StreamingSource3d::default(),
        Transform::from_xyz(1.0, 0.0, 0.0),
    ));

    first.update_with_delta(Duration::ZERO).unwrap();
    let state = first
        .world_mut()
        .unwrap()
        .remove_resource::<WorldPartitionState>()
        .unwrap();
    assert_eq!(
        state
            .demand
            .desired
            .keys()
            .map(|region| region.scene)
            .collect::<Vec<_>>(),
        [first_scene]
    );
    assert_eq!(
        state.last_grid_tick,
        second
            .world()
            .get_resource_change_ticks::<WorldPartitionGrid>()
            .map(|ticks| ticks.changed)
    );
    second.insert_resource(state).unwrap();
    second.update_with_delta(Duration::ZERO).unwrap();
    let state = second.world().resource::<WorldPartitionState>();
    assert_eq!(state.index_build_count, 2);
    assert_eq!(
        state
            .demand
            .desired
            .keys()
            .map(|region| region.scene)
            .collect::<Vec<_>>(),
        [second_scene]
    );
}

#[test]
fn reset_cancels_preloads_and_unloads_active_instances_before_reloading() {
    let mut app = app();
    let mut grid = grid_with_cell(0);
    let active = grid.cells[0].scene;
    let pending = "0193f100-2222-7000-8000-000000000002".parse().unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[active, pending],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    for scene in [active, pending] {
        load_asset_sync::<SceneAsset>(world, scene).unwrap();
    }
    world.insert_resource(grid.clone());
    world.spawn(StreamingSource3d::default());
    for _ in 0..4 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    let old = app
        .world()
        .resource::<WorldPartitionState>()
        .instance(active)
        .unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().state(old),
        Some(&SceneLoadState::Ready)
    );

    grid.cells.push(WorldPartitionCell {
        hlod_scene: None,
        scene: pending,
        ..grid.cells[0]
    });
    app.insert_resource(grid.clone()).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let ChunkPhase::Preloading(preload) =
        world.resource::<WorldPartitionState>().chunks[&RegionId::new(pending, [0; 3])].phase
    else {
        panic!("second chunk should still be preloading");
    };
    assert!(
        world
            .resource::<SceneManager>()
            .preload_progress(preload)
            .is_some()
    );
    world.resource_scope(|world, mut state: nara_ecs::Mut<WorldPartitionState>| {
        state.set_streaming_resources(17, []);
        state.reset(&mut world.resource_mut::<SceneManager>());
        assert_eq!(state.streaming_budget_report().device_generation, 17);
        assert!(state.chunks.is_empty());
        assert!(state.demand.desired.is_empty());
        assert_eq!(state.world_id, None);
    });
    assert!(
        world
            .resource::<SceneManager>()
            .preload_progress(preload)
            .is_none()
    );

    grid.cells.truncate(1);
    app.insert_resource(grid).unwrap();
    for _ in 0..4 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().resource::<SceneManager>().state(old).is_none());
    }
    let world = app.world();
    let new = world
        .resource::<WorldPartitionState>()
        .instance(active)
        .unwrap();
    assert_ne!(old, new);
    assert_eq!(
        world
            .resource::<SceneManager>()
            .ready_instances()
            .collect::<Vec<_>>(),
        [(new, active)]
    );
}

#[test]
fn moving_sources_test_only_nearby_cells_of_a_shared_resident_scene() {
    let resident = "0193f100-2222-7000-8000-000000000001".parse().unwrap();
    let unloaded = "0193f100-2222-7000-8000-000000000002".parse().unwrap();
    for explicit in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let cell = |x, scene| WorldPartitionCell {
            hlod_scene: None,
            coord: [if explicit { i32::MAX } else { x }, 0, 0],
            scene,
            bounds: explicit.then(|| {
                WorldPartitionBounds3d::new(
                    [f64::from(x), 0.0, 0.0],
                    [f64::from(x) + 1.0, 1.0, 1.0],
                )
                .unwrap()
            }),
            priority: 0,
        };
        world.insert_resource(WorldPartitionGrid {
            cell_size: 1.0,
            load_radius: 0.25,
            unload_radius: 1.0,
            max_concurrent_preloads: 0,
            cells: (0..16_384)
                .map(|index| cell(index * 100, resident))
                .chain([cell(0, unloaded)])
                .collect(),
            ..Default::default()
        });
        let sources = [0.5, 100.5].map(|x| {
            world
                .spawn((
                    StreamingSource3d::default(),
                    Transform::from_xyz(x, 0.5, 0.5),
                ))
                .id()
        });
        let owner = RegionId::new(resident, cell(0, resident).coord);
        world.resource_mut::<WorldPartitionState>().chunks.insert(
            owner,
            Chunk {
                phase: ChunkPhase::Backoff {
                    retry_at: u64::MAX,
                    inputs: None,
                },
                failures: 1,
            },
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            app.world()
                .resource::<WorldPartitionState>()
                .demand
                .desired
                .contains_key(&RegionId::new(unloaded, cell(0, unloaded).coord))
        );

        for (position, expected_resident) in [(1.75, true), (2.25, false)] {
            let world = app.world_mut().unwrap();
            for (source, x) in sources.into_iter().zip([position, position + 100.0]) {
                world.get_mut::<Transform>(source).unwrap().translation.x = x;
            }
            app.update_with_delta(Duration::ZERO).unwrap();
            let state = app.world().resource::<WorldPartitionState>();
            assert_eq!(state.chunks.contains_key(&owner), expected_resident);
            assert!(
                !state
                    .demand
                    .desired
                    .contains_key(&RegionId::new(unloaded, cell(0, unloaded).coord))
            );
            assert!(
                (1..=32).contains(&state.demand.visited_cells),
                "explicit bounds: {explicit}, visited {} cells",
                state.demand.visited_cells
            );
        }
    }
}

#[test]
fn budget_edits_take_effect_without_rebuilding_resource_or_authored_indices() {
    let scene = "0193f100-2222-7000-8000-000000000001".parse().unwrap();
    for authored in [false, true] {
        let mut app = app();
        let mut grid = WorldPartitionGridSource {
            cells: vec![WorldPartitionCellSource {
                hlod_scene: None,
                coord: Default::default(),
                scene,
                bounds: None,
                priority: 0,
            }],
            max_concurrent_preloads: 0,
            max_activations_per_frame: 0,
            ..Default::default()
        };
        let world = app.world_mut().unwrap();
        let entity = authored.then(|| world.spawn(grid.clone()).id());
        if !authored {
            world.insert_resource(WorldPartitionGrid::from(&grid));
        }
        world.spawn(StreamingSource3d::default());
        app.update_with_delta(Duration::ZERO).unwrap();
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.index_build_count, 1);
        assert_eq!(state.preload_count(), 0);

        let publish = |app: &mut App, grid: &WorldPartitionGridSource| {
            let world = app.world_mut().unwrap();
            if let Some(entity) = entity {
                world
                    .get_mut::<WorldPartitionGridSource>(entity)
                    .unwrap()
                    .clone_from(grid);
            } else {
                *world.resource_mut::<WorldPartitionGrid>() = WorldPartitionGrid::from(grid);
            }
            app.update_with_delta(Duration::ZERO).unwrap();
        };
        grid.max_concurrent_preloads = 1;
        grid.max_activations_per_frame = 2;
        publish(&mut app, &grid);
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.index_build_count, 1);
        assert_eq!(state.index_cell_comparisons, 1);
        assert_eq!(state.preload_count(), 1);

        grid.cells[0].coord.x = 50;
        publish(&mut app, &grid);
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.index_build_count, 2);
        assert_eq!(state.index_cell_comparisons, 2);
        assert!(state.demand.desired.is_empty());
        assert_eq!(state.preload_count(), 0);
    }
}

#[test]
fn runtime_budget_changes_apply_without_comparing_cells_in_either_schedule() {
    let scenes = [1, 2, 3].map(|i| {
        format!("0193f100-2222-7000-8000-{i:012x}")
            .parse::<AssetId>()
            .unwrap()
    });
    // Empty cooked scenes let both schedules advance ready preloads with only the runtime feature.
    let archive = empty_scene_archive(&scenes);

    for authored in [false, true] {
        let mut app = app();
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.clone()))
            .unwrap();
        let world = app.world_mut().unwrap();
        for scene in scenes {
            load_asset_sync::<SceneAsset>(world, scene).unwrap();
        }
        let grid = WorldPartitionGridSource {
            cells: (0..16_384)
                .map(|i| (IVec3::new(100 + i, 0, 0), scenes[0]))
                .chain(scenes.map(|scene| (IVec3::ZERO, scene)))
                .map(|(coord, scene)| WorldPartitionCellSource {
                    hlod_scene: None,
                    coord,
                    scene,
                    bounds: None,
                    priority: 0,
                })
                .collect(),
            max_concurrent_preloads: 0,
            max_activations_per_frame: 0,
            ..Default::default()
        };
        if authored {
            world.spawn(grid);
        } else {
            world.insert_resource(WorldPartitionGrid::from(&grid));
        }
        world.spawn(StreamingSource3d::default());
        app.update_with_delta(Duration::ZERO).unwrap();
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.index_build_count, 1);
        assert_eq!(state.index_cell_comparisons, 0);
        assert_eq!(state.preload_count(), 0);

        for (exact, preload_limit, activation_limit, preloads, activations) in [
            (true, Some(1), None, 1, 0),
            (false, Some(3), Some(0), 3, 0),
            (true, None, Some(1), 2, 1),
            (false, Some(0), Some(2), 0, 3),
        ] {
            app.insert_resource(WorldPartitionBudget {
                max_concurrent_preloads: preload_limit,
                max_activations_per_frame: activation_limit,
            })
            .unwrap();
            if exact {
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            } else {
                app.update_with_delta(Duration::ZERO).unwrap();
            }
            let state = app.world().resource::<WorldPartitionState>();
            assert_eq!(state.index_build_count, 1);
            assert_eq!(state.index_cell_comparisons, 0);
            assert_eq!(state.preload_count(), preloads);
            assert_eq!(
                scenes
                    .into_iter()
                    .filter(|&scene| state.instance(scene).is_some())
                    .count(),
                activations
            );
        }
    }
}

#[test]
fn shared_cameras_teleport_and_reload_without_leaking_partition_leases() {
    let mut app = app();
    let mut grid = grid_with_cell(0);
    grid.cell_size = 10.;
    grid.load_radius = 1.;
    grid.unload_radius = 2.;
    let scene = grid.cells[0].scene;
    let product = AssetProductRef::primary(scene);
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[scene],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(grid);
    world.insert_resource(PartitionResidencyBudget(AssetResidencyPolicy {
        bytes: Some((0, 0)),
        grace_frames: 1,
        ..Default::default()
    }));
    let handle = load_asset_sync::<SceneAsset>(world, scene).unwrap();
    let bytes = world
        .resource::<Assets<SceneAsset>>()
        .get(handle)
        .unwrap()
        .bytes()
        .len();
    let [a, b] = [1., 500.].map(|x| {
        world
            .spawn((StreamingSource3d::default(), Transform::from_xyz(x, 1., 1.)))
            .id()
    });
    let advance = |app: &mut App, n| {
        for _ in 0..n {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
    };
    let teleport = |app: &mut App, e, x| {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(e)
            .unwrap()
            .translation
            .x = x
    };
    let state = |app: &App| {
        app.world()
            .resource::<WorldPartitionState>()
            .residency_stats()
    };
    let instance = |app: &App| {
        app.world()
            .resource::<WorldPartitionState>()
            .instance(scene)
    };
    let snapshot = |app: &App| {
        app.world()
            .resource::<WorldPartitionState>()
            .residency_snapshot(app.world().resource::<SceneManager>())
            .unwrap()
    };
    let mut generation = 0;
    let mut previous = None;
    for cycle in 1..=3 {
        teleport(&mut app, a, 1.);
        let deadline = Instant::now() + Duration::from_secs(5);
        let current = loop {
            advance(&mut app, 1);
            if let Some(current) = instance(&app).filter(|&i| {
                app.world().resource::<SceneManager>().state(i) == Some(&SceneLoadState::Ready)
            }) {
                break current;
            }
            assert!(
                Instant::now() < deadline,
                "partition cycle {cycle} did not settle to Ready"
            );
            std::thread::yield_now();
        };
        assert_ne!(Some(current), previous);
        previous = Some(current);
        assert_eq!(
            app.world().resource::<SceneManager>().state(current),
            Some(&SceneLoadState::Ready)
        );
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .get_product_handle::<SceneAsset>(product),
            Some(handle)
        );
        assert_eq!(state(&app).pinned_count, 1);
        let view = snapshot(&app);
        let ready = view.resident_cells().next().unwrap().activation.unwrap();
        assert_eq!(ready.instance, current);
        assert!(ready.generation > generation);
        generation = ready.generation;
        teleport(&mut app, b, 1.);
        advance(&mut app, 1);
        teleport(&mut app, a, 500.);
        advance(&mut app, 3);
        assert_eq!(instance(&app), Some(current));
        let lease = app.world().resource::<AssetServer>().acquire_lease(product);
        teleport(&mut app, b, -500.);
        advance(&mut app, 4);
        assert_eq!(snapshot(&app).resident_cells().count(), 0);
        assert!(instance(&app).is_none());
        assert!(
            app.world()
                .resource::<SceneManager>()
                .state(current)
                .is_none()
        );
        assert_eq!(state(&app).resident_bytes, bytes);
        drop(lease);
        advance(&mut app, 1);
        assert_eq!(state(&app).resident_bytes, bytes);
        advance(&mut app, 1);
        assert_eq!(
            state(&app),
            PartitionResidencyStats {
                evicted_partitions: cycle,
                evicted_bytes: cycle * bytes as u64,
                resident_bytes: 0,
                peak_resident_bytes: bytes,
                pinned_count: 0
            }
        );
        assert!(
            !app.world()
                .resource::<Assets<SceneAsset>>()
                .contains(handle)
        );
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .leases()
                .lease_count(product),
            0
        );
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .preload_count(),
            0
        );
    }
}

#[test]
fn shared_texture_survives_twenty_boundary_crossings_and_a_teleport() {
    let mut app = app();
    let [a, b, far, texture] = [1, 2, 3, 4].map(|i| {
        format!("0193f100-2222-7000-8000-{i:012x}")
            .parse::<AssetId>()
            .unwrap()
    });
    let scenes = [a, b, far];
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &scenes,
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    for scene in scenes {
        load_asset_sync::<SceneAsset>(world, scene).unwrap();
    }
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.0,
        load_radius: 1.0,
        unload_radius: 1.5,
        max_concurrent_preloads: 3,
        max_activations_per_frame: 3,
        cells: [0, 1, 50]
            .into_iter()
            .zip(scenes)
            .map(|(x, scene)| WorldPartitionCell {
                hlod_scene: None,
                coord: [x, 0, 0],
                scene,
                bounds: None,
                priority: 0,
            })
            .collect(),
    });
    let product = AssetProductRef::primary(texture);
    let region = |scene| {
        RegionId::new(
            scene,
            [
                if scene == far {
                    50
                } else {
                    i32::from(scene == b)
                },
                0,
                0,
            ],
        )
    };
    let mut row =
        WorldPartitionState::resource_account(product, nara_asset::AssetVersion::from_raw(9));
    row.disk_payload_bytes = 13;
    row.cpu_decoded_bytes = 32;
    row.gpu_effective_bytes = 48;
    row.gpu_allocated_page_bytes = 64;
    row.gpu_staging_bytes = 7;
    row.in_flight_retirement_bytes = 3;
    let mut state = world.resource_mut::<WorldPartitionState>();
    state.set_streaming_limits(None, None, Some(74));
    state.set_streaming_resources(
        5,
        scenes.map(|owner| {
            let mut entry = row.clone();
            entry.owner_partitions = vec![region(owner), region(owner)];
            entry
        }),
    );
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(5., 5., 5.),
        ))
        .id();
    let mut sample = |x: f32, expected: &[AssetId]| {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(source)
            .unwrap()
            .translation
            .x = x;
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let report = world
            .resource::<WorldPartitionState>()
            .streaming_budget_report();
        assert_eq!(report.device_generation, 5);
        assert!(!report.over_budget);
        let owners = report.entries.iter().find(|e| e.product_ref == product);
        assert_eq!(
            world
                .resource::<AssetServer>()
                .leases()
                .lease_count(product),
            usize::from(!expected.is_empty())
        );
        if expected.is_empty() {
            assert!(report.entries.is_empty());
            assert_eq!(report.totals, accounting::StreamingTotals::default());
            return;
        }
        assert_eq!(
            owners.unwrap().owner_partitions,
            expected.iter().copied().map(region).collect::<Vec<_>>()
        );
        assert_eq!(report.totals.gpu_allocated_page_bytes, 64);
        assert_eq!(report.totals.gpu_effective_bytes, 48);
        let payload = report
            .entries
            .iter()
            .filter(|e| e.product_ref != product)
            .map(|e| e.disk_payload_bytes)
            .sum::<u64>();
        assert_eq!(report.totals.disk_payload_bytes, payload + 13);
        assert_eq!(report.totals.cpu_decoded_bytes, payload + 32);
    };
    sample(5., &[a]);
    for step in 0..20 {
        sample(10., &[a, b]);
        if step % 2 == 0 {
            sample(15., &[b]);
        } else {
            sample(5., &[a]);
        }
    }
    sample(505., &[far]);
    sample(1000., &[]);
}

#[test]
fn disk_cpu_and_page_pressure_throttle_speculation_without_rebuilding_demand() {
    let mut app = app();
    let [big, small] = [1, 2].map(|i| {
        format!("0193f100-2222-7000-8000-{i:012x}")
            .parse::<AssetId>()
            .unwrap()
    });
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[big, small],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        StreamingSource3d::default(),
        Transform::from_xyz(9., 1., 1.),
    ));
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.,
        load_radius: 2.,
        unload_radius: 3.,
        max_concurrent_preloads: 2,
        max_activations_per_frame: 0,
        cells: [big, small]
            .map(|scene| WorldPartitionCell {
                hlod_scene: None,
                coord: [1, 0, 0],
                scene,
                bounds: None,
                priority: 0,
            })
            .to_vec(),
    });
    let mut state = world.resource_mut::<WorldPartitionState>();
    state.set_streaming_resources(
        1,
        [big, small].map(|scene| {
            let mut row = WorldPartitionState::resource_account(
                AssetProductRef::primary(scene),
                nara_asset::AssetVersion::ZERO,
            );
            row.owner_partitions = vec![RegionId::new(scene, [1, 0, 0])];
            row.disk_payload_bytes = 4;
            row.cpu_decoded_bytes = 8;
            row.gpu_allocated_page_bytes = if scene == big { 64 } else { 16 };
            row
        }),
    );
    for (disk, cpu, gpu, count) in [(3, 8, 64, 0), (4, 7, 64, 0), (4, 8, 15, 0), (8, 16, 64, 1)] {
        app.world_mut()
            .unwrap()
            .resource_mut::<WorldPartitionState>()
            .set_streaming_limits(Some(disk), Some(cpu), Some(gpu));
        app.update_with_delta(Duration::ZERO).unwrap();
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.index_build_count, 1);
        assert_eq!(state.preload_count(), count);
        assert!(!state.chunks.contains_key(&RegionId::new(big, [1, 0, 0])));
    }
}

#[test]
fn equally_near_ready_scenes_activate_the_lower_pressure_revision_first() {
    let mut app = app();
    let [large, small, texture] = [1, 2, 3].map(|i| {
        format!("0193f100-2222-7000-8000-{i:012x}")
            .parse::<AssetId>()
            .unwrap()
    });
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[large, small],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    let mut grid = grid_with_cell(0);
    grid.max_concurrent_preloads = 2;
    grid.max_activations_per_frame = 0;
    grid.cells.push(WorldPartitionCell {
        hlod_scene: None,
        scene: small,
        ..grid.cells[0]
    });
    world.insert_resource(grid);
    world.spawn(StreamingSource3d::default());
    for scene in [large, small] {
        load_asset_sync::<SceneAsset>(world, scene).unwrap();
    }
    let mut state = world.resource_mut::<WorldPartitionState>();
    state.set_streaming_limits(None, None, Some(64));
    state.set_streaming_resources(
        7,
        [(large, 1, 64), (small, 2, 16)].map(|(scene, revision, bytes)| {
            let mut row = WorldPartitionState::resource_account(
                AssetProductRef::primary(texture),
                nara_asset::AssetVersion::from_raw(revision),
            );
            row.owner_partitions.push(RegionId::new(scene, [0; 3]));
            row.gpu_allocated_page_bytes = bytes;
            row
        }),
    );
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    let state = app.world().resource::<WorldPartitionState>();
    assert_eq!(state.preload_count(), 2);
    let report = state.streaming_budget_report();
    assert_eq!(report.totals.gpu_allocated_page_bytes, 80);
    assert!(report.over_budget);
    app.insert_resource(WorldPartitionBudget {
        max_activations_per_frame: Some(1),
        ..Default::default()
    })
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let state = app.world().resource::<WorldPartitionState>();
    assert!(state.instance(small).is_some());
    assert!(state.instance(large).is_none());
}

#[test]
fn multiple_cells_share_a_canonical_region_across_reordering() {
    let mut grid = grid_with_cell(5);
    let scene = grid.cells[0].scene;
    grid.cells.push(WorldPartitionCell {
        hlod_scene: None,
        coord: [-2, 0, 0],
        ..grid.cells[0]
    });
    let mut index = PartitionIndex::default();
    grid.cell_size = 1.;
    let expected = RegionId::new(scene, [-2, 0, 0]);
    for _ in 0..2 {
        assert!(index.update(&grid, &mut 0));
        assert_eq!(index.region_at([5.5, 0.5, 0.5]), Some(expected));
        assert_eq!(index.region_at([-1.5, 0.5, 0.5]), Some(expected));
        assert_eq!(index.owner(scene), expected);
        grid.cells.reverse();
    }
}

#[test]
fn region_lookup_does_not_clamp_out_of_range_coordinates_to_edge_cells() {
    let mut grid = grid_with_cell(0);
    grid.cells[0].coord = [i32::MAX, 0, 0];
    let mut index = PartitionIndex::default();
    index.update(&grid, &mut 0);
    let edge = f64::from(i32::MAX) * f64::from(grid.cell_size);
    assert!(index.region_at([edge, 0., 0.]).is_some());
    assert_eq!(index.region_at([edge * 2., 0., 0.]), None);
    assert_eq!(index.region_at([f64::NAN, 0., 0.]), None);
}

#[test]
fn snapshot_coverage_is_order_independent_and_respects_explicit_pins() {
    let cell = grid_with_cell(0).cells[0];
    let mut rows: Vec<_> = (-20..20)
        .map(|x| {
            (
                WorldPartitionCell {
                    hlod_scene: None,
                    coord: [x, 0, 0],
                    ..cell
                },
                None,
                false,
            )
        })
        .collect();
    let bounds = WorldPartitionBounds3d::new([-0.5, 0., 0.], [0.5, 1., 1.]).unwrap();
    rows.push((
        WorldPartitionCell {
            hlod_scene: None,
            coord: [100, 0, 0],
            bounds: Some(bounds),
            ..cell
        },
        None,
        true,
    ));
    let snapshot = PartitionResidencySnapshot::from_cells(1., rows.iter().copied()).unwrap();
    rows.reverse();
    assert_eq!(
        snapshot,
        PartitionResidencySnapshot::from_cells(1., rows).unwrap()
    );
    assert_eq!(snapshot.pinned_cells().count(), 1);
    for x in -21..21 {
        let bounds =
            WorldPartitionBounds3d::new([f64::from(x), 0., 0.], [f64::from(x + 1), 1., 1.])
                .unwrap();
        assert_eq!(
            snapshot.is_released(bounds),
            (-20..20).contains(&x) && !(-1..=0).contains(&x)
        );
    }
}

#[test]
fn direct_visit_retains_coverage_through_retirement_acknowledgement() {
    use crate::SceneActivationGate;
    let mut app = app();
    let grid = grid_with_cell(0);
    let scene = grid.cells[0].scene;
    let region = RegionId::new(scene, [0; 3]);
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[scene],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(grid);
    load_asset_sync::<SceneAsset>(world, scene).unwrap();
    let instance = world
        .resource_mut::<SceneManager>()
        .load_region_scene(region);
    let snapshot = |app: &App| {
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.instance_for_region(region), None);
        state
            .residency_snapshot(app.world().resource::<SceneManager>())
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.world().resource::<SceneManager>().state(instance) != Some(&SceneLoadState::Ready) {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(Instant::now() < deadline);
    }
    let ready = snapshot(&app);
    let row = ready.cells()[0];
    let key = row.activation.unwrap();
    assert_eq!((key.region, key.instance), (region, instance));
    assert!(!row.pinned && !ready.is_released(row.bounds));

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<SceneActivationGate>()
        .register_retire_participant("nav");
    world.resource_mut::<SceneManager>().despawn_scene(instance);
    for _ in 0..2 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            app.world()
                .resource::<SceneActivationGate>()
                .is_retire_pending(key)
        );
        let pending = snapshot(&app);
        assert_eq!(pending.cells()[0].activation, None);
        assert!(pending.cells()[0].pinned && !pending.is_released(row.bounds));
    }
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<SceneActivationGate>()
            .ack_retire(key, "nav")
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(snapshot(&app).is_released(row.bounds));
}

fn pressure_ledger() -> nara_asset::MemoryLedgerResource {
    nara_core::MemoryLedger::new(nara_core::MemoryCeilingProfile::Custom {
        cpu_linear_cap_bytes: 100,
        gpu_resident_cap_bytes: 100,
    })
    .into()
}

#[test]
fn shared_pressure_hysteresis_and_policy_restoration() {
    use MemoryPressureLevel::*;
    use nara_core::MemoryDomain::CpuSceneStaging;
    let ledger = pressure_ledger();
    let mut reservations = Vec::new();
    assert_eq!(crate::runtime::cpu_pressure(None), Nominal);
    let policy = AssetResidencyPolicy {
        bytes: Some((100, 80)),
        count: Some((0, 0)),
        grace_frames: 8,
    };
    for (usage, level) in [
        (74, Nominal),
        (75, Elevated),
        (89, Elevated),
        (90, Critical),
        (85, Critical),
        (79, Elevated),
        (64, Nominal),
    ] {
        reservations.truncate(usage);
        while reservations.len() < usage {
            reservations.push(ledger.record_unbounded(CpuSceneStaging, 1));
        }
        assert_eq!(crate::runtime::cpu_pressure(Some(&ledger)), level);
        let effective = retention_policy(policy, level);
        assert_eq!(effective.count, Some((0, 0)));
        match level {
            Nominal => assert_eq!(effective, policy),
            Elevated => assert_eq!(effective.bytes, Some((50, 40))),
            Critical => assert_eq!(effective.grace_frames, 0),
        }
    }
    for bytes in [None, Some((0, 0))] {
        let policy = AssetResidencyPolicy {
            bytes,
            ..Default::default()
        };
        assert_eq!(retention_policy(policy, Nominal), policy);
    }
}

fn pressure_frame(app: &mut App, exact: bool) {
    if exact {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    } else {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
}

#[test]
fn stationary_sources_resume_after_pressure_without_rebuilding_geometry() {
    use crate::{SceneTransition, SceneTransitionKind, SceneTransitionRequest};
    use nara_core::MemoryDomain::CpuSceneStaging;
    for exact in [false, true] {
        let mut app = app();
        let scenes = [1, 2, 3, 4, 5, 6].map(|i| {
            format!("0193f100-2222-7000-8000-{i:012x}")
                .parse::<AssetId>()
                .unwrap()
        });
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
            &scenes,
        )))
        .unwrap();
        let world = app.world_mut().unwrap();
        let handles = scenes.map(|id| load_asset_sync::<SceneAsset>(world, id).unwrap());
        world.insert_resource(WorldPartitionGrid {
            cell_size: 10.,
            load_radius: 50.,
            unload_radius: 60.,
            max_concurrent_preloads: 6,
            max_activations_per_frame: 0,
            cells: scenes
                .into_iter()
                .enumerate()
                .map(|(x, scene)| WorldPartitionCell {
                    hlod_scene: None,
                    coord: [x as i32, 0, 0],
                    scene,
                    bounds: None,
                    priority: x as i32,
                })
                .collect(),
        });
        world.spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(1., 1., 1.),
        ));
        world.spawn(StreamingVolume3d {
            scenes: vec![scenes[1]],
            ..Default::default()
        });
        let ledger = pressure_ledger();
        let _elevated = ledger.record_unbounded(CpuSceneStaging, 75);
        world.insert_resource(ledger.clone());
        let mut pool = crate::EntityPool::default();
        pool.prewarm(world, "actors", 8, |w| w.spawn_empty().id());
        world.insert_resource(pool);
        pressure_frame(&mut app, exact);
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.preload_count(), 3);
        assert_eq!(
            app.world()
                .resource::<crate::EntityPool>()
                .stats("actors")
                .idle,
            4
        );
        app.world_mut()
            .unwrap()
            .remove_resource::<nara_asset::MemoryLedgerResource>();
        pressure_frame(&mut app, exact);
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .preload_count(),
            6
        );
        let world = app.world_mut().unwrap();
        let manual = world
            .resource_mut::<SceneManager>()
            .preload_scene(scenes[2]);
        world
            .resource_mut::<SceneTransition>()
            .begin_transition(
                SceneTransitionRequest::new(scenes[3], SceneTransitionKind::Immediate)
                    .with_hold_min_duration(Duration::from_secs(60)),
            )
            .unwrap();
        let _critical = ledger.record_unbounded(CpuSceneStaging, 15);
        world.insert_resource(ledger);
        for _ in 0..1000 {
            pressure_frame(&mut app, exact);
            let state = app.world().resource::<WorldPartitionState>();
            assert_eq!(state.preload_count(), 2);
            assert_eq!(state.demand.desired.len(), 2);
            assert_eq!(state.index_build_count, 1);
        }
        let world = app.world_mut().unwrap();
        assert_eq!(
            world.resource::<crate::EntityPool>().stats("actors").idle,
            0
        );
        assert_eq!(
            world.resource::<SceneManager>().preload_progress(manual),
            Some(&SceneLoadProgress::Ready)
        );
        for (i, h) in handles.into_iter().enumerate() {
            assert_eq!(
                world.resource::<Assets<SceneAsset>>().contains(h),
                i < 4,
                "scene {i}"
            );
        }
        assert_eq!(
            world
                .resource::<WorldPartitionState>()
                .residency_stats()
                .evicted_partitions,
            2
        );
        world.insert_resource(pressure_ledger());
        pressure_frame(&mut app, exact);
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .preload_count(),
            6
        );
    }
}

#[test]
fn late_cancelled_load_and_previously_unloaded_cache_are_reclaimed_without_budget() {
    use nara_core::MemoryDomain::CpuSceneStaging;
    for late in [false, true] {
        let mut app = app();
        let mut grid = grid_with_cell(1);
        grid.max_activations_per_frame = usize::from(!late);
        let scene = grid.cells[0].scene;
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
            &[scene],
        )))
        .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(grid);
        let source = world
            .spawn((
                StreamingSource3d::default(),
                Transform::from_xyz(1., 1., 1.),
            ))
            .id();
        if !late {
            load_asset_sync::<SceneAsset>(world, scene).unwrap();
        }
        pressure_frame(&mut app, false);
        if !late {
            for _ in 0..4 {
                pressure_frame(&mut app, false);
            }
            assert!(
                app.world()
                    .resource::<WorldPartitionState>()
                    .instance(scene)
                    .is_some()
            );
            app.world_mut().unwrap().despawn(source);
            for _ in 0..4 {
                pressure_frame(&mut app, false);
            }
            let state = app.world().resource::<WorldPartitionState>();
            assert!(state.instance(scene).is_none());
            assert!(state.residency_stats().resident_bytes > 0);
        }
        let ledger = pressure_ledger();
        let _critical = ledger.record_unbounded(CpuSceneStaging, 90);
        app.world_mut().unwrap().insert_resource(ledger);
        pressure_frame(&mut app, true);
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .preload_count(),
            0
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while app
            .world()
            .resource::<WorldPartitionState>()
            .residency_stats()
            .evicted_partitions
            == 0
        {
            assert!(Instant::now() < deadline, "late={late}");
            pressure_frame(&mut app, false);
            std::thread::yield_now();
        }
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .residency_stats()
                .resident_bytes,
            0
        );
    }
}

#[test]
fn critical_preserves_active_retiring_and_independently_leased_scenes() {
    use crate::{SceneActivationGate, SceneActivationKey};
    let mut app = app();
    let grid = grid_with_cell(1);
    let scene = grid.cells[0].scene;
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[scene],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(grid);
    let handle = load_asset_sync::<SceneAsset>(world, scene).unwrap();
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(1., 1., 1.),
        ))
        .id();
    world
        .resource_mut::<SceneActivationGate>()
        .register_retire_participant("pressure");
    for _ in 0..5 {
        pressure_frame(&mut app, false);
    }
    let instance = app
        .world()
        .resource::<WorldPartitionState>()
        .instance(scene)
        .unwrap();
    let manager = app.world().resource::<SceneManager>();
    let key = SceneActivationKey::new(
        manager.region(instance).unwrap(),
        instance,
        manager.generation(instance).unwrap(),
    );
    let ledger = pressure_ledger();
    let _critical = ledger.record_unbounded(nara_core::MemoryDomain::CpuSceneStaging, 90);
    app.world_mut().unwrap().insert_resource(ledger);
    for _ in 0..3 {
        pressure_frame(&mut app, true);
    }
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .instance(scene),
        Some(instance)
    );
    app.world_mut().unwrap().despawn(source);
    for _ in 0..4 {
        pressure_frame(&mut app, false);
    }
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<SceneManager>()
            .state(instance)
            .is_some_and(SceneLoadState::is_retiring)
    );
    assert!(world.resource::<Assets<SceneAsset>>().contains(handle));
    let lease = world
        .resource::<AssetServer>()
        .acquire_lease(AssetProductRef::primary(scene));
    assert!(
        world
            .resource_mut::<SceneActivationGate>()
            .ack_retire(key, "pressure")
    );
    for _ in 0..4 {
        pressure_frame(&mut app, true);
    }
    assert!(
        app.world()
            .resource::<Assets<SceneAsset>>()
            .contains(handle)
    );
    drop(lease);
    pressure_frame(&mut app, false);
    assert!(
        !app.world()
            .resource::<Assets<SceneAsset>>()
            .contains(handle)
    );
}

#[test]
fn elevated_sweep_breaks_equal_age_ties_by_stable_product_key() {
    let mut app = app();
    let scenes = [1, 2].map(|i| {
        format!("0193f100-2222-7000-8000-{i:012x}")
            .parse::<AssetId>()
            .unwrap()
    });
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &scenes,
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handles = scenes.map(|id| load_asset_sync::<SceneAsset>(world, id).unwrap());
    let mut grid = grid_with_cell(0);
    grid.max_activations_per_frame = 0;
    grid.cells.insert(
        0,
        WorldPartitionCell {
            hlod_scene: None,
            scene: scenes[1],
            ..grid.cells[0]
        },
    );
    world.insert_resource(grid);
    let source = world.spawn(StreamingSource3d::default()).id();
    pressure_frame(&mut app, false);
    let world = app.world_mut().unwrap();
    world.despawn(source);
    let ledger = pressure_ledger();
    let _pressure = ledger.record_unbounded(nara_core::MemoryDomain::CpuSceneStaging, 75);
    world.insert_resource(ledger);
    world.insert_resource(PartitionResidencyBudget(AssetResidencyPolicy {
        count: Some((2, 2)),
        ..Default::default()
    }));
    for _ in 0..3 {
        pressure_frame(&mut app, false);
    }
    let assets = app.world().resource::<Assets<SceneAsset>>();
    assert!(!assets.contains(handles[0]));
    assert!(assets.contains(handles[1]));
    assert_eq!(
        app.world().resource::<PartitionResidencyBudget>().0.count,
        Some((2, 2))
    );
}

#[test]
fn paused_elapsed_pressure_cancels_speculation_and_reclaims_unloaded_scenes() {
    for host_pause in [false, true] {
        let mut app = app();
        let mut grid = grid_with_cell(0);
        let cached = grid.cells[0].scene;
        let speculative = "0193f100-2222-7000-8000-000000000002".parse().unwrap();
        grid.cell_size = 10.;
        grid.load_radius = 12.;
        grid.unload_radius = 15.;
        grid.max_activations_per_frame = 1;
        grid.cells.push(WorldPartitionCell {
            hlod_scene: None,
            scene: speculative,
            coord: [5, 0, 0],
            bounds: None,
            priority: 0,
        });
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
            &[cached, speculative],
        )))
        .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(grid);
        let handles =
            [cached, speculative].map(|id| load_asset_sync::<SceneAsset>(world, id).unwrap());
        let source = world
            .spawn((
                StreamingSource3d::default(),
                Transform::from_xyz(1., 1., 1.),
            ))
            .id();
        for _ in 0..5 {
            pressure_frame(&mut app, false);
        }
        assert!(
            app.world()
                .resource::<WorldPartitionState>()
                .instance(cached)
                .is_some()
        );
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<WorldPartitionGrid>()
            .max_activations_per_frame = 0;
        world.get_mut::<Transform>(source).unwrap().translation.x = 41.;
        pressure_frame(&mut app, true);
        for _ in 0..4 {
            pressure_frame(&mut app, false);
        }
        let state = app.world().resource::<WorldPartitionState>();
        assert_eq!(state.frame, 10);
        assert!(state.instance(cached).is_none());
        assert!(
            app.world()
                .resource::<Assets<SceneAsset>>()
                .contains(handles[0])
        );
        assert_eq!(state.preload_count(), 1);
        assert_eq!(state.cache.revisions.len(), 2);
        assert!(state.demand.desired.values().all(|d| d.speculative()));
        let ledger = pressure_ledger();
        let _critical = ledger.record_unbounded(nara_core::MemoryDomain::CpuSceneStaging, 90);
        let world = app.world_mut().unwrap();
        world.insert_resource(ledger);
        world
            .resource_mut::<WorldPartitionGrid>()
            .max_activations_per_frame = 2;
        world.get_mut::<Transform>(source).unwrap().translation.x = 51.;
        world
            .resource_mut::<nara_app::RuntimeTimeSettings>()
            .set_paused(!host_pause);
        for frame in 11..=14 {
            if host_pause {
                app.update_display_boundary(true).unwrap();
            } else {
                app.update_with_delta(Duration::from_millis(16)).unwrap();
            }
            let state = app.world().resource::<WorldPartitionState>();
            assert_eq!(state.frame, frame);
            assert!(state.chunks.is_empty());
            assert!(state.demand.ordered.is_empty());
        }
        let assets = app.world().resource::<Assets<SceneAsset>>();
        assert!(handles.into_iter().all(|handle| !assets.contains(handle)));
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .residency_stats()
                .evicted_partitions,
            2
        );
    }
}

#[test]
fn stationary_unbudgeted_frames_skip_historical_revision_scans() {
    let mut app = app();
    pressure_frame(&mut app, false);
    let world = app.world_mut().unwrap();
    let mut state = world.resource_mut::<WorldPartitionState>();
    for i in 0..1024 {
        let id = format!("0193f100-2222-7000-8000-{i:012x}").parse().unwrap();
        state.cache.revisions.insert(id, CachedScene::default());
    }
    for _ in 0..20 {
        pressure_frame(&mut app, false);
    }
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .cache
            .revision_visits,
        0
    );
    app.insert_resource(PartitionResidencyBudget::default())
        .unwrap();
    pressure_frame(&mut app, true);
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .cache
            .revision_visits,
        1024
    );
}

#[test]
fn stationary_failed_activation_loses_critical_speculative_pin() {
    let mut app = app();
    let mut grid = grid_with_cell(1);
    grid.cell_size = 10.;
    grid.load_radius = 12.;
    grid.unload_radius = 15.;
    let scene = grid.cells[0].scene;
    let region = RegionId::new(scene, grid.cells[0].coord);
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(empty_scene_archive(
        &[scene],
    )))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(grid);
    let handle = load_asset_sync::<SceneAsset>(world, scene).unwrap();
    world.spawn((
        StreamingSource3d::default(),
        Transform::from_xyz(1., 1., 1.),
    ));
    let ledger = pressure_ledger();
    let _critical = ledger.record_unbounded(nara_core::MemoryDomain::CpuSceneStaging, 90);
    world.insert_resource(ledger);
    let instance = world
        .resource_mut::<SceneManager>()
        .switch_scene_validated(scene, |_| Err("reject activation".into()));
    world.resource_mut::<WorldPartitionState>().chunks.insert(
        region,
        Chunk {
            phase: ChunkPhase::Activating(instance),
            failures: 0,
        },
    );
    let mut observed_backoff = false;
    for _ in 0..6 {
        pressure_frame(&mut app, false);
        let state = app.world().resource::<WorldPartitionState>();
        if matches!(
            state.chunks.get(&region).map(|c| &c.phase),
            Some(ChunkPhase::Backoff { .. })
        ) {
            observed_backoff = true;
            assert!(state.demand.desired.is_empty());
            assert!(state.demand.ordered.is_empty());
        }
    }
    assert!(observed_backoff);
    let state = app.world().resource::<WorldPartitionState>();
    assert!(state.demand.desired.is_empty());
    assert!(state.demand.ordered.is_empty());
    assert!(
        !app.world()
            .resource::<Assets<SceneAsset>>()
            .contains(handle)
    );
    assert_eq!(state.residency_stats().evicted_partitions, 1);
}

#[test]
fn invalid_volumes_never_match_streaming_sources() {
    use crate::spatial::Aabb3d;
    use nara_reflect::{ComponentValue, Schema};

    let sources = [Source {
        entity: Entity::PLACEHOLDER,
        exempt: false,
        position: [0.; 3],
        radius: 1.,
    }];
    let valid = StreamingVolume3d {
        shape: StreamingVolumeShape3d::Box {
            bounds: Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap(),
        },
        ..Default::default()
    };
    assert!(overlaps_volume(
        &sources,
        &valid,
        &GlobalTransform::default(),
        [0.; 3],
        10.
    ));
    // Directly exercise overlaps_volume on invalid public Sphere radii.
    for radius in [-1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let volume = StreamingVolume3d {
            shape: StreamingVolumeShape3d::Sphere { radius },
            ..Default::default()
        };
        assert!(!overlaps_volume(
            &sources,
            &volume,
            &GlobalTransform::default(),
            [0.; 3],
            10.
        ));
    }
    // Verify invalid box bounds are rejected at both Aabb3d::new and component decode boundaries.
    for (min, max) in [
        (Vec3::NAN, Vec3::ONE),
        (Vec3::ZERO, Vec3::splat(f32::INFINITY)),
        (Vec3::X * 2., Vec3::ONE),
    ] {
        assert!(Aabb3d::new(min, max).is_none());
    }
    let inverted = StreamingVolume3d {
        shape: StreamingVolumeShape3d::Box {
            bounds: Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap(),
        },
        ..Default::default()
    };
    let mut encoded = inverted.encode_component().unwrap();
    if let ComponentValue::Map(ref mut root) = encoded
        && let Some(ComponentValue::Map(shape)) = root.get_mut("shape")
        && let Some(ComponentValue::Map(box_fields)) = shape.get_mut("Box")
        && let Some(ComponentValue::Map(bounds)) = box_fields.get_mut("bounds")
    {
        bounds.insert(
            "min".into(),
            ComponentValue::Map(
                [
                    ("x".into(), ComponentValue::f64(2.0).unwrap()),
                    ("y".into(), ComponentValue::f64(0.0).unwrap()),
                    ("z".into(), ComponentValue::f64(0.0).unwrap()),
                ]
                .into_iter()
                .collect(),
            ),
        );
    }
    assert!(StreamingVolume3d::decode_component((&encoded).into()).is_err());
}
