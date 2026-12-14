use std::time::Duration;

use nara_asset::{
    AssetAppExt, AssetPlugin, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
    load_asset_sync,
};
use nara_core::IVec3;
use nara_reflect::ComponentRegistryPlugin;

use super::*;
use crate::cooked::wire;
use crate::spatial::{Spatial3dPlugin, Transform3d};
use crate::{
    SceneAsset, ScenePlugin, WorldPartitionBounds3d, WorldPartitionCell, WorldPartitionCellSource,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        Spatial3dPlugin,
        WorldPartitionPlugin,
    ))
    .unwrap();
    app
}

fn grid_with_cell(x: i32) -> WorldPartitionGrid {
    WorldPartitionGrid {
        cells: vec![WorldPartitionCell {
            coord: [x, 0, 0],
            scene: "0193f100-2222-7000-8000-000000000001".parse().unwrap(),
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    }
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
fn moving_sources_test_only_nearby_cells_of_a_shared_resident_scene() {
    let resident = "0193f100-2222-7000-8000-000000000001".parse().unwrap();
    let unloaded = "0193f100-2222-7000-8000-000000000002".parse().unwrap();
    for explicit in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let cell = |x, scene| WorldPartitionCell {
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
                    Transform3d::from_xyz(x, 0.5, 0.5),
                ))
                .id()
        });
        world.resource_mut::<WorldPartitionState>().chunks.insert(
            resident,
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
                .contains_key(&unloaded)
        );

        for (position, expected_resident) in [(1.75, true), (2.25, false)] {
            let world = app.world_mut().unwrap();
            for (source, x) in sources.into_iter().zip([position, position + 100.0]) {
                world.get_mut::<Transform3d>(source).unwrap().translation.x = x;
            }
            app.update_with_delta(Duration::ZERO).unwrap();
            let state = app.world().resource::<WorldPartitionState>();
            assert_eq!(state.chunks.contains_key(&resident), expected_resident);
            assert!(!state.demand.desired.contains_key(&unloaded));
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
    let mut bytes = wire::MAGIC.to_vec();
    bytes.extend(wire::VERSION.to_le_bytes());
    bytes.extend([0; 10]); // Header flags and the entity and column counts.
    bytes.extend(wire::schema_digest([]));
    bytes.extend([0; 16]); // Immediate/deferred dependencies and animation bindings.
    let entries = scenes
        .map(|scene| NpakInput::new(scene, NpakEntryKind::Scene, &bytes, NpakCompression::None));
    let archive =
        std::sync::Arc::new(NpakArchive::from_bytes(encode_npak(&entries).unwrap()).unwrap());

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
