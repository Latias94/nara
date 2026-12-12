use std::time::Duration;

use nara_asset::AssetPlugin;
use nara_reflect::ComponentRegistryPlugin;

use super::*;
use crate::spatial::{Spatial3dPlugin, Transform3d};
use crate::{ScenePlugin, WorldPartitionBounds3d, WorldPartitionCell, WorldPartitionCellSource};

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
        assert_eq!(state.preload_count(), 1);

        grid.cell_size *= 2.0;
        publish(&mut app, &grid);
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .index_build_count,
            2
        );
    }
}
