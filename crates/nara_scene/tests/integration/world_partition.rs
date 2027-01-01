use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
};
use nara_core::{AssetId, IVec3, Vec3};
use nara_ecs::Disabled;
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentTypeId};
use nara_scene::{
    FloatingOrigin3d, SceneInstanceId, SceneLoadProgress, SceneLoadState, SceneManager,
    SceneMember, ScenePlugin, SceneTransition, SceneTransitionKind, SceneTransitionRequest,
    StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldOriginOffset3d,
    WorldPartitionBounds3d, WorldPartitionCell, WorldPartitionCellSource, WorldPartitionGrid,
    WorldPartitionGridSource, WorldPartitionPlugin, WorldPartitionState,
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    cook::cook_flattened_scene,
    spatial::{GlobalTransform, SpatialPlugin, Transform},
    switch_scene_sync,
};

fn id(suffix: u8) -> String {
    format!("0193f100-2222-7000-8000-0000000000{suffix:02x}")
}

fn catalog() -> ComponentSchemaCatalog {
    ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap()
}

#[test]
fn partition_schema_cooks_cell_and_volume_scenes_as_deferred_dependencies() {
    let cell = id(1).parse().unwrap();
    let volume = id(2).parse().unwrap();
    let proxy = id(5).parse().unwrap();
    let mut setup = SceneEntity::new(id(3).parse().unwrap(), "Streaming setup");
    setup.set(&FloatingOrigin3d).unwrap();
    setup.set(&StreamingSource3d::default()).unwrap();
    setup
        .set(&StreamingVolume3d {
            scenes: vec![volume],
            ..Default::default()
        })
        .unwrap();
    let mut grid = WorldPartitionGridSource {
        cells: vec![WorldPartitionCellSource {
            hlod_scene: Some(proxy),
            coord: IVec3::ZERO,
            scene: cell,
            bounds: None,
            priority: 1,
        }],
        ..Default::default()
    };
    setup.set(&grid).unwrap();
    let grid_type = ComponentTypeId::new("nara.WorldPartitionGrid");
    assert_eq!(setup.components[&grid_type].version().get(), 1);
    let mut document = SceneDocument::new(id(4).parse().unwrap());
    document.entities.push(setup);
    let output = cook_flattened_scene(&document, &catalog()).unwrap();
    assert!(output.asset_dependencies.is_empty());
    assert_eq!(
        output.deferred_asset_dependencies,
        [
            AssetProductRef::primary(cell),
            AssetProductRef::primary(volume),
            AssetProductRef::primary(proxy)
        ]
    );
    grid.unload_radius = grid.load_radius;
    assert!(document.entities[0].set(&grid).is_err());
}

fn partition_app<const N: usize>(scenes: [AssetId; N]) -> App {
    let documents = scenes.map(|scene| {
        let mut root = SceneEntity::new(id(20).parse().unwrap(), "Chunk root");
        root.set(&Transform::from_xyz(50_000.5, 1.0, 0.0)).unwrap();
        let mut child = SceneEntity::new(id(21).parse().unwrap(), "Chunk child");
        child.parent = Some(root.id);
        child.set(&Transform::from_xyz(1.0, 2.0, 3.0)).unwrap();
        let mut document = SceneDocument::new(scene.to_string().parse().unwrap());
        document.entities.extend([root, child]);
        (scene, document)
    });
    app_with_source(partition_source(documents))
}

fn partition_source(
    documents: impl IntoIterator<Item = (AssetId, SceneDocument)>,
) -> RuntimeAssetSource {
    let schemas = catalog();
    let bytes: Vec<_> = documents
        .into_iter()
        .map(|(id, document)| (id, cook_flattened_scene(&document, &schemas).unwrap().bytes))
        .collect();
    let inputs: Vec<_> = bytes
        .iter()
        .map(|(id, bytes)| NpakInput::new(*id, NpakEntryKind::Scene, bytes, NpakCompression::None))
        .collect();
    RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap(),
    ))
}

fn app_with_source(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        WorldPartitionPlugin,
    ))
    .unwrap();
    app.set_asset_source(source).unwrap();
    app
}

fn chunk_instance(app: &App, scene: AssetId) -> Option<SceneInstanceId> {
    let world = app.world();
    let instance = world.resource::<WorldPartitionState>().instance(scene)?;
    (world.resource::<SceneManager>().state(instance) == Some(&SceneLoadState::Ready))
        .then_some(instance)
}

fn until<T>(app: &mut App, mut ready: impl FnMut(&App) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(output) = ready(app) {
            return output;
        }
        assert!(Instant::now() < deadline, "partition did not settle");
        std::thread::yield_now();
    }
}

#[test]
fn exact_steps_commit_main_and_partition_scenes_without_update_or_extract() {
    use nara_app::{CoreStage, FixedTime};
    use nara_asset::load_asset_sync;
    use nara_scene::SceneAsset;

    let main = id(7).parse().unwrap();
    let chunk = id(8).parse().unwrap();
    let run = || {
        let mut app = partition_app([main, chunk]);
        for stage in [CoreStage::Update, CoreStage::Extract] {
            app.add_systems(stage, || {
                panic!("exact steps must only poll services and run fixed schedules")
            })
            .unwrap();
        }
        let world = app.world_mut().unwrap();
        for scene in [main, chunk] {
            load_asset_sync::<SceneAsset>(world, scene).unwrap();
        }
        let main_instance = world.resource_mut::<SceneManager>().switch_scene(main);
        world.insert_resource(WorldPartitionGrid {
            cells: vec![WorldPartitionCell {
                hlod_scene: None,
                scene: chunk,
                coord: [0; 3],
                bounds: None,
                priority: 0,
            }],
            ..Default::default()
        });
        world.spawn((StreamingSource3d::default(), Transform::IDENTITY));
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            app.world().resource::<SceneManager>().main_instance(),
            Some(main_instance)
        );
        for tick in 2..=6 {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            if let Some(instance) = chunk_instance(&app, chunk) {
                let entities = app
                    .world()
                    .resource::<SceneManager>()
                    .entities(instance)
                    .unwrap();
                return (tick, instance, entities.keys().copied().collect::<Vec<_>>());
            }
        }
        panic!("the resident partition scene must activate during service polls");
    };
    assert_eq!(run(), run());
}

#[test]
#[ignore = "Release idle-frame benchmark"]
fn idle_partition_100k_cells_four_sources() {
    let scene_id = |index| {
        format!("0193f100-2222-7000-8000-{index:012x}")
            .parse::<AssetId>()
            .unwrap()
    };
    let scenes = [0, 1, 2, 3].map(scene_id);
    let mut app = partition_app(scenes);
    let world = app.world_mut().unwrap();
    *world.resource_mut::<WorldPartitionGrid>() = WorldPartitionGrid {
        cell_size: 1.0,
        load_radius: 0.25,
        unload_radius: 0.5,
        cells: (0..100_000)
            .map(|index| WorldPartitionCell {
                hlod_scene: None,
                coord: [index % 100, index / 100 % 10, index / 1_000],
                scene: scene_id(index),
                bounds: None,
                priority: 0,
            })
            .collect(),
        ..Default::default()
    };
    for x in [0.5, 1.5, 2.5, 3.5] {
        world.spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(x, 0.5, 0.5),
        ));
    }
    until(&mut app, |app| {
        scenes
            .iter()
            .all(|&scene| chunk_instance(app, scene).is_some())
            .then_some(())
    });
    for _ in 0..100 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }

    let mut samples: Vec<_> = (0..1_000)
        .map(|_| {
            let start = Instant::now();
            app.update_with_delta(Duration::ZERO).unwrap();
            start.elapsed()
        })
        .collect();
    samples.sort_unstable();
    let p50 = samples[samples.len() / 2].as_secs_f64() * 1_000.0;
    println!("100,000 cells / 4 sources: idle frame P50 = {p50:.6} ms");
    if !cfg!(debug_assertions) {
        assert!(p50 < 0.05, "idle frame P50 exceeded 0.05 ms");
    }
}

#[test]
fn sub_cell_motion_enters_load_radius_and_retains_the_chunk_until_unload_radius() {
    let scene = id(1).parse().unwrap();
    let mut app = partition_app([scene]);
    let world = app.world_mut().unwrap();
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.0,
        load_radius: 0.5,
        unload_radius: 1.0,
        cells: vec![WorldPartitionCell {
            hlod_scene: None,
            coord: [1, 0, 0],
            scene,
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    });
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(9.25, 0.5, 0.5),
        ))
        .id();
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .preload_count(),
            0
        );
        assert_eq!(
            app.world()
                .resource::<WorldPartitionState>()
                .instance(scene),
            None
        );
    }

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .translation
        .x = 9.5;
    let resident = until(&mut app, |app| chunk_instance(app, scene));
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .translation
        .x = 9.25;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(chunk_instance(&app, scene), Some(resident));
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .translation
        .x = 8.75;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(chunk_instance(&app, scene), None);

    app.world_mut()
        .unwrap()
        .get_mut::<StreamingSource3d>(source)
        .unwrap()
        .radius_override = Some(1.25);
    assert_ne!(until(&mut app, |app| chunk_instance(app, scene)), resident);
}

#[test]
fn explicit_bounds_query_uses_absolute_boxes_and_rebuilds_after_grid_edits() {
    let [regular, explicit, far] = [1, 2, 3].map(|index| id(index).parse().unwrap());
    let mut app = partition_app([regular, explicit, far]);
    let world = app.world_mut().unwrap();
    let near_box = WorldPartitionBounds3d::new([0.25; 3], [0.75; 3]);
    let mut cells = vec![
        WorldPartitionCell {
            hlod_scene: None,
            coord: [0; 3],
            scene: regular,
            bounds: None,
            priority: 0,
        },
        WorldPartitionCell {
            hlod_scene: None,
            coord: [i32::MAX; 3],
            scene: explicit,
            bounds: near_box,
            priority: 0,
        },
    ];
    cells.extend((1..=16).map(|index| {
        let x = f64::from(index) * 100.0;
        WorldPartitionCell {
            hlod_scene: None,
            coord: [0; 3],
            scene: far,
            bounds: WorldPartitionBounds3d::new([x, 0.0, 0.0], [x + 50.0, 1.0, 1.0]),
            priority: 0,
        }
    }));
    world.insert_resource(WorldPartitionGrid {
        cell_size: 1.0,
        load_radius: 0.0,
        unload_radius: 0.25,
        cells,
        ..Default::default()
    });
    world.spawn((
        StreamingSource3d::default(),
        Transform::from_xyz(0.5, 0.5, 0.5),
    ));
    let (regular_instance, explicit_instance) = until(&mut app, |app| {
        Some((
            chunk_instance(app, regular)?,
            chunk_instance(app, explicit)?,
        ))
    });
    assert_eq!(
        app.world().resource::<WorldPartitionState>().instance(far),
        None
    );

    let mut grid = app
        .world_mut()
        .unwrap()
        .resource_mut::<WorldPartitionGrid>();
    grid.cells[1].bounds = WorldPartitionBounds3d::new([200.0; 3], [201.0; 3]);
    grid.cells.last_mut().unwrap().bounds = near_box;
    until(&mut app, |app| chunk_instance(app, far));
    assert_eq!(chunk_instance(&app, regular), Some(regular_instance));
    assert_eq!(chunk_instance(&app, explicit), None);
    assert_eq!(
        app.world()
            .resource::<SceneManager>()
            .state(explicit_instance),
        None
    );
}

#[test]
fn origin_offset_invalidates_stationary_sources_and_rebase_preserves_residency() {
    let [near, shifted] = [1, 2].map(|index| id(index).parse().unwrap());
    let mut app = partition_app([near, shifted]);
    let world = app.world_mut().unwrap();
    let base = 2_000_000_000;
    world.insert_resource(WorldPartitionGrid {
        cell_size: 1.0,
        load_radius: 0.0,
        unload_radius: 0.25,
        cells: [(0, near), (base, shifted)]
            .map(|(x, scene)| WorldPartitionCell {
                hlod_scene: None,
                coord: [x, 0, 0],
                scene,
                bounds: None,
                priority: 0,
            })
            .to_vec(),
        ..Default::default()
    });
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(0.5, 0.5, 0.5),
        ))
        .id();
    until(&mut app, |app| chunk_instance(app, near));
    app.world_mut()
        .unwrap()
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset[0] = f64::from(base);
    let instance = until(&mut app, |app| chunk_instance(app, shifted));
    assert_eq!(chunk_instance(&app, near), None);

    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(4_096.0, 0.0, 0.0)));
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let offset = *world.resource::<WorldOriginOffset3d>();
    let position = world.get::<GlobalTransform>(source).unwrap().translation();
    assert_eq!(offset.accumulated_offset[0], f64::from(base) + 4_096.0);
    assert_eq!(
        offset.local_to_world_f64(position),
        [f64::from(base) + 0.5, 0.5, 0.5]
    );
    assert_eq!(chunk_instance(&app, shifted), Some(instance));
}

#[test]
fn streaming_sources_and_volumes_respect_exempt_domains_and_domain_changes() {
    use nara_scene::spatial::{ChildOf, OriginExempt};

    for volume_case in [false, true] {
        let [near, shifted] = [1, 2].map(|index| id(index).parse().unwrap());
        let mut app = partition_app([near, shifted]);
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<WorldOriginOffset3d>()
            .accumulated_offset[0] = 4096.0;
        world.insert_resource(WorldPartitionGrid {
            cell_size: 1.0,
            load_radius: 0.0,
            unload_radius: 0.25,
            cells: if volume_case {
                vec![]
            } else {
                [(0, near), (4096, shifted)]
                    .map(|(x, scene)| WorldPartitionCell {
                        hlod_scene: None,
                        coord: [x, 0, 0],
                        scene,
                        bounds: None,
                        priority: 0,
                    })
                    .to_vec()
            },
            ..Default::default()
        });
        let domain = world.spawn(OriginExempt).id();
        let source = world
            .spawn((
                StreamingSource3d::default(),
                Transform::from_xyz(0.5, 0.5, 0.5),
                ChildOf(domain),
            ))
            .id();
        let changing = if volume_case {
            world
                .spawn((
                    StreamingVolume3d {
                        scenes: vec![near],
                        ..Default::default()
                    },
                    Transform::from_xyz(0.5, 0.5, 0.5),
                    ChildOf(domain),
                ))
                .id()
        } else {
            source
        };
        until(&mut app, |app| chunk_instance(app, near));
        assert_eq!(chunk_instance(&app, shifted), None);
        app.world_mut()
            .unwrap()
            .entity_mut(changing)
            .remove::<ChildOf>();
        if volume_case {
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(chunk_instance(&app, near), None);
        } else {
            until(&mut app, |app| chunk_instance(app, shifted));
            assert_eq!(chunk_instance(&app, near), None);
        }
        app.world_mut()
            .unwrap()
            .entity_mut(changing)
            .insert(ChildOf(domain));
        until(&mut app, |app| chunk_instance(app, near));
        assert_eq!(chunk_instance(&app, shifted), None);
    }
}

#[test]
fn volume_edits_and_removal_invalidate_demand_with_a_stationary_source() {
    let [first, second] = [1, 2].map(|index| id(index).parse().unwrap());
    let mut app = partition_app([first, second]);
    let world = app.world_mut().unwrap();
    world.spawn((StreamingSource3d::default(), Transform::default()));
    let volume = world
        .spawn((
            StreamingVolume3d {
                scenes: vec![first],
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    until(&mut app, |app| chunk_instance(app, first));

    app.world_mut()
        .unwrap()
        .get_mut::<StreamingVolume3d>(volume)
        .unwrap()
        .scenes = vec![second];
    until(&mut app, |app| chunk_instance(app, second));
    assert_eq!(chunk_instance(&app, first), None);
    assert!(app.world_mut().unwrap().despawn(volume));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(chunk_instance(&app, second), None);
}

#[test]
fn swapping_disabled_volumes_in_one_frame_replaces_the_pinned_scene() {
    let scenes = [1, 2].map(|index| id(index).parse().unwrap());
    let mut app = partition_app(scenes);
    let world = app.world_mut().unwrap();
    world.spawn(StreamingSource3d::default());
    let [first, second] = scenes.map(|scene| {
        world
            .spawn(StreamingVolume3d {
                scenes: vec![scene],
                ..Default::default()
            })
            .id()
    });
    until(&mut app, |app| {
        Some((
            chunk_instance(app, scenes[0])?,
            chunk_instance(app, scenes[1])?,
        ))
    });
    app.world_mut().unwrap().entity_mut(second).insert(Disabled);
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert!(chunk_instance(&app, scenes[0]).is_some());
    assert_eq!(chunk_instance(&app, scenes[1]), None);

    let world = app.world_mut().unwrap();
    world.entity_mut(first).insert(Disabled);
    world.entity_mut(second).remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let state = app.world().resource::<WorldPartitionState>();
    assert_eq!(state.instance(scenes[0]), None);
    assert_eq!(state.preload_count(), 1);
    until(&mut app, |app| chunk_instance(app, scenes[1]));
}

#[test]
fn reentering_an_absolute_main_preserves_the_anchor_and_resident_chunk() {
    let main = id(1).parse().unwrap();
    let chunk = id(2).parse().unwrap();
    let mut entry = SceneDocument::new(id(1).parse().unwrap());
    let mut config = SceneEntity::new(id(5).parse().unwrap(), "Partition");
    config
        .set(&WorldPartitionGridSource {
            cell_size: 1.0,
            load_radius: 0.0,
            unload_radius: 1.0,
            cells: vec![WorldPartitionCellSource {
                hlod_scene: None,
                coord: IVec3::new(50_000, 0, 0),
                scene: chunk,
                bounds: None,
                priority: 0,
            }],
            ..Default::default()
        })
        .unwrap();
    let mut player = SceneEntity::new(id(6).parse().unwrap(), "Player");
    player.parent = Some(config.id);
    player.set(&FloatingOrigin3d).unwrap();
    player.set(&StreamingSource3d::default()).unwrap();
    player
        .set(&Transform::from_xyz(50_000.5, 0.0, 0.0))
        .unwrap();
    let player_id = player.id;
    entry.entities.extend([config, player]);

    let mut app = app_with_source(partition_source([
        (main, entry),
        (chunk, SceneDocument::new(id(2).parse().unwrap())),
    ]));
    let original = switch_scene_sync(app.world_mut().unwrap(), main).unwrap();
    let resident = until(&mut app, |app| chunk_instance(app, chunk));
    let offset = *app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(offset.accumulated_offset, [50_000.5, 0.0, 0.0]);

    enum Switch {
        Sync,
        Queued,
        Preloaded,
        Transition,
    }
    for method in [
        Switch::Sync,
        Switch::Queued,
        Switch::Preloaded,
        Switch::Transition,
    ] {
        let previous = app
            .world()
            .resource::<SceneManager>()
            .main_instance()
            .unwrap();
        let reentry = match method {
            Switch::Sync => switch_scene_sync(app.world_mut().unwrap(), main).unwrap(),
            Switch::Queued => app
                .world_mut()
                .unwrap()
                .resource_mut::<SceneManager>()
                .switch_scene(main),
            Switch::Preloaded => {
                let preload = app
                    .world_mut()
                    .unwrap()
                    .resource_mut::<SceneManager>()
                    .preload_scene(main);
                until(&mut app, |app| {
                    (app.world()
                        .resource::<SceneManager>()
                        .preload_progress(preload)
                        == Some(&SceneLoadProgress::Ready))
                    .then_some(())
                });
                app.world_mut()
                    .unwrap()
                    .resource_mut::<SceneManager>()
                    .switch_to_preloaded_scene(preload)
                    .unwrap()
            }
            Switch::Transition => {
                app.world_mut()
                    .unwrap()
                    .resource_mut::<SceneTransition>()
                    .begin_transition(SceneTransitionRequest::new(
                        main,
                        SceneTransitionKind::Immediate,
                    ))
                    .unwrap();
                until(&mut app, |app| {
                    app.world()
                        .resource::<SceneManager>()
                        .main_instance()
                        .filter(|&current| current != previous)
                })
            }
        };
        until(&mut app, |app| {
            (app.world().resource::<SceneManager>().main_instance() == Some(reentry)).then_some(())
        });
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        assert_ne!(reentry, original);
        assert_eq!(manager.state(previous), None);
        assert_eq!(*world.resource::<WorldOriginOffset3d>(), offset);
        let player = manager.entities(reentry).unwrap()[&player_id];
        assert_eq!(
            world.get::<GlobalTransform>(player).unwrap().translation(),
            Vec3::ZERO
        );
        assert_eq!(chunk_instance(&app, chunk), Some(resident));
    }
}

#[test]
fn absolute_main_offsets_implicit_roots_and_keeps_descendants_local() {
    let main = id(1).parse().unwrap();
    let mut document = SceneDocument::new(id(1).parse().unwrap());
    let mut group = SceneEntity::new(id(2).parse().unwrap(), "Partition");
    group.set(&WorldPartitionGridSource::default()).unwrap();
    let mut player = SceneEntity::new(id(3).parse().unwrap(), "Implicit spatial root");
    player.parent = Some(group.id);
    player.set(&FloatingOrigin3d).unwrap();
    player.set(&StreamingSource3d::default()).unwrap();
    let mut child = SceneEntity::new(id(4).parse().unwrap(), "Local child");
    child.parent = Some(player.id);
    child.set(&Transform::from_xyz(0.25, 0.0, 0.0)).unwrap();
    let ids = [group.id, player.id, child.id];
    document.entities.extend([group, player, child]);

    let mut app = app_with_source(partition_source([(main, document)]));
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset = [500.0, 0.0, 0.0];
    let active = switch_scene_sync(world, main).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let scene = world.resource::<SceneManager>().entities(active).unwrap();
    let [group, player, child] = ids.map(|id| scene[&id]);
    assert!(world.get::<Transform>(group).is_none());
    assert_eq!(
        world.get::<Transform>(player).unwrap().translation.x,
        -500.0
    );
    assert_eq!(world.get::<Transform>(child).unwrap().translation.x, 0.25);
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation().x,
        -499.75
    );
}

#[test]
fn cooked_explicit_bounds_preserve_meter_scale_streaming_at_large_offsets() {
    let main = id(1).parse().unwrap();
    let chunk = id(2).parse().unwrap();
    let min = [1_000_000_001.0, -1.0, -1.0];
    let max = [1_000_000_002.0, 1.0, 1.0];
    let bounds = WorldPartitionBounds3d::new(min, max).unwrap();
    assert!(WorldPartitionBounds3d::new(max, min).is_none());
    assert!(WorldPartitionBounds3d::new([f64::NAN, -1.0, -1.0], max).is_none());

    let mut document = SceneDocument::new(id(1).parse().unwrap());
    let mut config = SceneEntity::new(id(5).parse().unwrap(), "Thin partition cell");
    config
        .set(&WorldPartitionGridSource {
            cells: vec![WorldPartitionCellSource {
                hlod_scene: None,
                coord: IVec3::ZERO,
                scene: chunk,
                bounds: Some(bounds),
                priority: 0,
            }],
            load_radius: 0.0,
            unload_radius: 0.25,
            ..Default::default()
        })
        .unwrap();
    let config_id = config.id;
    document.entities.push(config);
    let authored = document.to_ron_with(catalog().components()).unwrap();
    let mut app = app_with_source(partition_source([
        (main, SceneDocument::parse(&authored).unwrap()),
        (chunk, SceneDocument::new(id(2).parse().unwrap())),
    ]));
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset = [1_000_000_000.0, 0.0, 0.0];
    let active = switch_scene_sync(world, main).unwrap();
    let manager = world.resource::<SceneManager>();
    let entity = manager.entities(active).unwrap()[&config_id];
    let grid = world.get::<WorldPartitionGridSource>(entity).unwrap();
    assert_eq!(grid.cells[0].bounds, Some(bounds));
    assert_eq!(
        manager.asset_lease(active).unwrap().products(),
        [AssetProductRef::primary(main)]
    );

    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(0.5, 0.0, 0.0),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        0
    );

    let move_source = |app: &mut App, x| {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(source)
            .unwrap()
            .translation
            .x = x;
    };
    move_source(&mut app, 1.25);
    let instance = until(&mut app, |app| chunk_instance(app, chunk));
    move_source(&mut app, 2.125);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(chunk_instance(&app, chunk), Some(instance));
    move_source(&mut app, 2.5);
    until(&mut app, |app| {
        app.world()
            .resource::<SceneManager>()
            .state(instance)
            .is_none()
            .then_some(())
    });
}

#[test]
fn chunk_conversion_offsets_the_first_transform_under_grouping_nodes_only() {
    let chunk = id(1).parse().unwrap();
    let mut document = SceneDocument::new(id(1).parse().unwrap());
    let group = SceneEntity::new(id(30).parse().unwrap(), "Group");
    let mut first = SceneEntity::new(id(20).parse().unwrap(), "First spatial root");
    first.parent = Some(group.id);
    first
        .set(&Transform::from_xyz(16_777_218.0, 0.0, 0.0))
        .unwrap();
    let mut nested_group = SceneEntity::new(id(40).parse().unwrap(), "Nested group");
    nested_group.parent = Some(first.id);
    let mut child = SceneEntity::new(id(10).parse().unwrap(), "Local child");
    child.parent = Some(nested_group.id);
    child.set(&Transform::from_xyz(0.25, 0.0, 0.0)).unwrap();
    let mut second = SceneEntity::new(id(31).parse().unwrap(), "Second spatial root");
    second.parent = Some(group.id);
    second
        .set(&Transform::from_xyz(16_777_216.0, 0.0, 0.0))
        .unwrap();
    let ids = [group.id, nested_group.id, first.id, child.id, second.id];
    document
        .entities
        .extend([group, first, nested_group, child, second]);
    let mut app = app_with_source(partition_source([(chunk, document)]));
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset = [16_777_217.0, 0.0, 0.0];
    world.insert_resource(WorldPartitionGrid {
        cell_size: 1.0,
        cells: vec![WorldPartitionCell {
            hlod_scene: None,
            coord: [16_777_217, 0, 0],
            scene: chunk,
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    });
    world.spawn(StreamingSource3d::default());
    let instance = until(&mut app, |app| chunk_instance(app, chunk));
    let world = app.world();
    let entities = world.resource::<SceneManager>().entities(instance).unwrap();
    let [group, nested_group, first, child, second] = ids.map(|id| entities[&id]);
    assert!(world.get::<Transform>(group).is_none());
    assert!(world.get::<Transform>(nested_group).is_none());
    for (entity, local, global) in [(first, 1.0, 1.0), (child, 0.25, 1.25), (second, -1.0, -1.0)] {
        assert_eq!(world.get::<Transform>(entity).unwrap().translation.x, local);
        assert_eq!(
            world
                .get::<GlobalTransform>(entity)
                .unwrap()
                .translation()
                .x,
            global
        );
    }
}

#[test]
fn spatial_partition_preloads_limits_activation_and_unloads_with_hysteresis() {
    let scenes: [AssetId; 3] = [1, 2, 3].map(|number| id(number).parse().unwrap());
    let mut app = partition_app(scenes);
    let world = app.world_mut().unwrap();
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.0,
        load_radius: 2.0,
        unload_radius: 4.0,
        max_concurrent_preloads: 2,
        max_activations_per_frame: 1,
        cells: [1, 0]
            .map(|i| WorldPartitionCell {
                hlod_scene: None,
                coord: [5000, 0, 0],
                scene: scenes[i],
                bounds: None,
                priority: i as i32,
            })
            .to_vec(),
    });
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(25_000.0, 0.0, 0.0)))
        .id();
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(50_001.0, 0.0, 0.0),
        ))
        .id();
    world.spawn((
        StreamingVolume3d {
            shape: StreamingVolumeShape3d::Sphere { radius: 4.0 },
            exit_margin: 2.0,
            scenes: vec![scenes[2]],
        },
        Transform::from_xyz(50_000.0, 0.0, 0.0),
    ));
    let ready = |app: &App, scene| {
        let world = app.world();
        let instance = world.resource::<WorldPartitionState>().instance(scene)?;
        (world.resource::<SceneManager>().state(instance) == Some(&SceneLoadState::Ready))
            .then_some(instance)
    };
    let tick = |app: &mut App| app.update_with_delta(Duration::ZERO).unwrap();
    tick(&mut app);
    assert_eq!(
        app.world()
            .resource::<WorldOriginOffset3d>()
            .accumulated_offset,
        [25_000.0, 0.0, 0.0]
    );
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        2
    );
    assert!(scenes.iter().all(|&scene| ready(&app, scene).is_none()));
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation
        .x = 25_000.0;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut active = [None; 3];
    while active.iter().any(Option::is_none) {
        tick(&mut app);
        let next = scenes.map(|scene| ready(&app, scene));
        assert!(
            app.world()
                .resource::<WorldPartitionState>()
                .preload_count()
                <= 2
        );
        assert!(
            next.iter()
                .zip(active)
                .filter(|(new, old)| new.is_some() && old.is_none())
                .count()
                <= 1
        );
        active = next;
        assert!(Instant::now() < deadline, "chunks did not activate");
        std::thread::yield_now();
    }
    let instances = active.map(Option::unwrap);
    let world = app.world();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
    let manager = world.resource::<SceneManager>();
    let entities: Vec<_> = instances
        .iter()
        .flat_map(|instance| manager.entities(*instance).unwrap().values().copied())
        .collect();
    for pair in entities.as_chunks::<2>().0.iter() {
        let root = world.get::<GlobalTransform>(pair[0]).unwrap().translation();
        let child = world.get::<GlobalTransform>(pair[1]).unwrap().translation();
        assert_eq!(root, Vec3::new(0.5, 1.0, 0.0));
        assert_eq!(child, Vec3::new(1.5, 3.0, 3.0));
    }
    for x in [3.9, 4.1, 3.95, 5.9, -1.9, -2.1, -1.95, -3.9] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(source)
            .unwrap()
            .translation
            .x = x;
        tick(&mut app);
        assert_eq!(scenes.map(|scene| ready(&app, scene)), active);
    }
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .translation
        .x = -6.25;
    tick(&mut app);
    tick(&mut app);
    let world = app.world_mut().unwrap();
    assert_eq!(world.query::<&SceneMember>().iter(world).count(), 0);
    assert!(
        entities
            .into_iter()
            .all(|entity| world.get_entity(entity).is_err())
    );
    assert!(
        instances
            .into_iter()
            .all(|instance| world.resource::<SceneManager>().state(instance).is_none())
    );
}

#[test]
fn partition_rolls_back_a_chunk_invalidated_during_commit_and_can_retry() {
    use nara_ecs::{Messages, Resource};
    use nara_scene::SceneEvent;

    #[derive(Resource)]
    struct RejectChunk(bool);

    let scene = id(1).parse::<AssetId>().unwrap();
    let mut app = partition_app([scene]);
    let world = app.world_mut().unwrap();
    world.insert_resource(RejectChunk(true));
    world
        .register_component_hooks::<SceneMember>()
        .on_add(|mut world, context| {
            if world
                .get_resource::<RejectChunk>()
                .is_some_and(|flag| flag.0)
            {
                world
                    .commands()
                    .entity(context.entity)
                    .remove::<Transform>();
            }
        });
    world.spawn(WorldPartitionGridSource {
        cells: vec![WorldPartitionCellSource {
            hlod_scene: None,
            coord: IVec3::new(5000, 0, 0),
            scene,
            bounds: None,
            priority: 0,
        }],
        cell_size: 10.0,
        load_radius: 2.0,
        unload_radius: 4.0,
        ..Default::default()
    });
    world.spawn((FloatingOrigin3d, Transform::from_xyz(50_000.0, 0.0, 0.0)));
    world.spawn((
        StreamingSource3d::default(),
        Transform::from_xyz(50_001.0, 0.0, 0.0),
    ));
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let deadline = Instant::now() + Duration::from_secs(5);
    let failed = loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(instance) = events
            .read(app.world().resource::<Messages<SceneEvent>>())
            .find_map(|event| match *event {
                SceneEvent::Failed {
                    instance, scene_id, ..
                } if scene_id == scene => Some(instance),
                _ => None,
            })
        {
            break instance;
        }
        assert!(
            Instant::now() < deadline,
            "partition activation did not fail"
        );
        std::thread::yield_now();
    };
    let world = app.world_mut().unwrap();
    assert_eq!(world.query::<&SceneMember>().iter(world).count(), 0);
    assert!(world.resource::<SceneManager>().entities(failed).is_none());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        0
    );

    app.world_mut().unwrap().resource_mut::<RejectChunk>().0 = false;
    let recovered = until(&mut app, |app| chunk_instance(app, scene));
    assert_ne!(recovered, failed);
    let manager = app.world().resource::<SceneManager>();
    assert!(manager.state(failed).is_none());
    assert_eq!(manager.entities(recovered).unwrap().len(), 2);
}

#[test]
fn failed_chunk_requeues_on_remount_before_its_backoff_expires() {
    let missing = id(1).parse().unwrap();
    let placeholder = id(2).parse().unwrap();
    let mut app = partition_app([placeholder]);
    let world = app.world_mut().unwrap();
    world.insert_resource(WorldPartitionGrid {
        cells: vec![WorldPartitionCell {
            hlod_scene: None,
            coord: [0; 3],
            scene: missing,
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    });
    world.spawn(StreamingSource3d::default());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        1
    );
    until(&mut app, |app| {
        (app.world()
            .resource::<WorldPartitionState>()
            .preload_count()
            == 0)
            .then_some(())
    });
    app.set_asset_source(partition_source([(
        missing,
        SceneDocument::new(id(1).parse().unwrap()),
    )]))
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .preload_count(),
        1
    );
    until(&mut app, |app| chunk_instance(app, missing));
}

#[test]
fn overlapping_partition_scenes_keep_separate_live_and_saved_entities() {
    use nara_scene::{
        ChunkCoord2d, ChunkEntityPersistedState, PartitionChunkLedger, PartitionLedgerSnapshot,
    };
    let scenes = [1, 2, 3].map(|n| id(n).parse().unwrap());
    let [ground, upper, additive] = scenes;
    let coord = ChunkCoord2d::new(0, 0);
    let child = id(21).parse().unwrap();
    let mut app = partition_app(scenes);
    let world = app.world_mut().unwrap();
    world.init_resource::<PartitionChunkLedger>();
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.,
        load_radius: 15.,
        unload_radius: 20.,
        cells: scenes
            .map(|scene| WorldPartitionCell {
                hlod_scene: None,
                scene,
                coord: [0, 0, i32::from(scene == upper)],
                bounds: None,
                priority: 0,
            })
            .to_vec(),
        ..Default::default()
    });
    let source = world
        .spawn((StreamingSource3d::default(), Transform::IDENTITY))
        .id();
    let ready = |app: &App| {
        scenes
            .iter()
            .all(|&s| chunk_instance(app, s).is_some())
            .then_some(())
    };
    until(&mut app, ready);
    let world = app.world_mut().unwrap();
    assert!(PartitionChunkLedger::reconcile_world(world).is_empty());
    world.resource_scope(|world, mut ledger: nara_ecs::Mut<PartitionChunkLedger>| {
        assert_eq!(ledger.active_instance(coord), None);
        for scene in scenes {
            assert_eq!(ledger.live_entity_count((coord, scene)), 2);
            assert_eq!(ledger.chunk_visit_count((coord, scene)), 1);
        }
        assert!(ledger.despawn_and_record(world, coord, ground, child));
        for (scene, value) in [(upper, "upper"), (additive, "additive")] {
            assert_eq!(
                ledger.record_mutated_in_world(world, coord, scene, child, "level", value),
                1
            );
            let live = ledger.live_entity((coord, scene), child).unwrap();
            assert_eq!(
                world.get::<ChunkEntityPersistedState>(live).unwrap().state["level"],
                value
            );
        }
        assert_eq!(ledger.duplicate_spawns_prevented(), 0);
    });
    world.entity_mut(source).remove::<StreamingSource3d>();
    until(&mut app, |app| {
        scenes
            .iter()
            .all(|&s| {
                app.world()
                    .resource::<PartitionChunkLedger>()
                    .active_instance((coord, s))
                    .is_none()
            })
            .then_some(())
    });
    let world = app.world_mut().unwrap();
    let saved = world.resource::<PartitionChunkLedger>().snapshot();
    let restored = PartitionChunkLedger::try_from_snapshot(
        PartitionLedgerSnapshot::decode_bytes(&saved.try_encode_bytes().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(restored.snapshot(), saved);
    world.insert_resource(restored);
    world
        .entity_mut(source)
        .insert(StreamingSource3d::default());
    until(&mut app, ready);
    for _ in 0..4 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    let world = app.world();
    let ledger = world.resource::<PartitionChunkLedger>();
    for scene in scenes {
        assert_eq!(ledger.chunk_visit_count((coord, scene)), 2);
        assert_eq!(
            ledger.active_instance((coord, scene)),
            chunk_instance(&app, scene)
        );
    }
    assert!(ledger.is_despawned((coord, ground), child));
    assert_eq!(ledger.live_entity_count((coord, ground)), 1);
    for (scene, value) in [(upper, "upper"), (additive, "additive")] {
        let live = ledger.live_entity((coord, scene), child).unwrap();
        assert_eq!(
            world.get::<ChunkEntityPersistedState>(live).unwrap().state["level"],
            value
        );
    }
    assert_eq!(ledger.duplicate_spawns_prevented(), 0);
    assert_eq!(ledger.despawned_entities_suppressed(), 1);
    assert_eq!(ledger.mutated_entities_restored(), 2);
}

#[test]
fn backoff_releases_budget_for_the_next_eligible_scene() {
    let [missing, available] = [1, 2].map(|n| id(n).parse().unwrap());
    let mut app = partition_app([available]);
    let world = app.world_mut().unwrap();
    world.spawn((
        StreamingSource3d::default(),
        Transform::from_xyz(9., 1., 1.),
    ));
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.,
        load_radius: 2.,
        unload_radius: 3.,
        cells: [missing, available]
            .map(|scene| WorldPartitionCell {
                hlod_scene: None,
                scene,
                coord: [1, 0, 0],
                bounds: None,
                priority: i32::from(scene == missing),
            })
            .to_vec(),
        ..Default::default()
    });
    let mut state = world.resource_mut::<WorldPartitionState>();
    state.set_streaming_limits(Some(4), None, None);
    state.set_streaming_resources(
        1,
        [missing, available].map(|scene| {
            let mut row = WorldPartitionState::resource_account(
                AssetProductRef::primary(scene),
                nara_asset::AssetVersion::ZERO,
            );
            row.disk_payload_bytes = 4;
            row.owner_partitions = vec![nara_scene::RegionId::new(scene, [1, 0, 0])];
            row
        }),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<WorldPartitionState>()
            .streaming_budget_report()
            .entries[0]
            .owner_partitions,
        [nara_scene::RegionId::new(missing, [1, 0, 0])]
    );
    until(&mut app, |app| {
        let state = app.world().resource::<WorldPartitionState>();
        let rows = &state.streaming_budget_report().entries;
        assert!(
            !rows.is_empty(),
            "the failed request must hand off its reservation immediately"
        );
        (rows[0].owner_partitions == [nara_scene::RegionId::new(available, [1, 0, 0])])
            .then_some(())
    });
    until(&mut app, |app| chunk_instance(app, available));
}

#[test]
fn hlod_survives_preparation_and_reversal_without_double_publication() {
    use nara_scene::SceneWorkBudget;
    let detail = id(1).parse().unwrap();
    let proxy = id(2).parse().unwrap();
    let mut app = partition_app([detail, proxy]);
    let world = app.world_mut().unwrap();
    world.insert_resource(SceneWorkBudget::deterministic(1, 1, 1));
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.,
        load_radius: 1.,
        unload_radius: 5.,
        cells: vec![WorldPartitionCell {
            coord: [0; 3],
            scene: detail,
            hlod_scene: Some(proxy),
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    });
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(16., 0., 0.),
        ))
        .id();
    let first = until(&mut app, |a| chunk_instance(a, proxy));
    let move_to = |app: &mut App, x| {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(source)
            .unwrap()
            .translation
            .x = x
    };
    let assert_one = |app: &App| {
        let world = app.world();
        let snapshot = world
            .resource::<WorldPartitionState>()
            .residency_snapshot(world.resource::<SceneManager>())
            .unwrap();
        let visit = snapshot
            .resident_cells()
            .next()
            .unwrap()
            .activation
            .unwrap();
        assert_eq!(
            world
                .iter_entities()
                .filter(|e| e.contains::<SceneMember>() && !e.contains::<Disabled>())
                .count(),
            2
        );
        visit
    };
    let mut stale = Vec::new();
    for _ in 0..3 {
        move_to(&mut app, 5.);
        let pending = until(&mut app, |app| {
            assert_eq!(assert_one(app).instance, first);
            let id = app
                .world()
                .resource::<WorldPartitionState>()
                .instance(detail)?;
            matches!(
                app.world().resource::<SceneManager>().state(id),
                Some(SceneLoadState::Preparing { .. })
            )
            .then_some(id)
        });
        stale.push(pending);
        move_to(&mut app, 16.);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(assert_one(&app).instance, first);
        assert!(
            app.world()
                .resource::<WorldPartitionState>()
                .instance(detail)
                .is_none()
        );
    }
    for (x, scene) in [(5., detail), (16., proxy), (5., detail)] {
        move_to(&mut app, x);
        let new = until(&mut app, |app| {
            let key = assert_one(app);
            (key.region.scene == scene).then_some(key.instance)
        });
        assert!(!stale.contains(&new));
        assert_ne!(new, first);
    }
}

#[test]
fn authored_cell_without_hlod_defaults_to_detail_only() {
    use nara_reflect::{ComponentValue, SchemaValue};
    let cell = WorldPartitionCellSource {
        coord: IVec3::ZERO,
        scene: id(1).parse().unwrap(),
        hlod_scene: None,
        bounds: None,
        priority: 0,
    };
    let ComponentValue::Map(mut fields) = cell.encode().unwrap() else {
        panic!("expected a record")
    };
    fields.remove("hlod_scene");
    let value = ComponentValue::Map(fields);
    assert_eq!(
        WorldPartitionCellSource::decode((&value).into(), "cell").unwrap(),
        cell
    );
}

fn layered_grid(shared: bool, alias: bool) -> (App, nara_ecs::Entity, AssetId, AssetId) {
    let [detail, proxy, other] = [1, 2, 3].map(|n| id(n).parse().unwrap());
    let mut app = partition_app([detail, proxy, other]);
    let world = app.world_mut().unwrap();
    let mut cells = vec![WorldPartitionCell {
        coord: [0; 3],
        scene: detail,
        hlod_scene: Some(if alias { detail } else { proxy }),
        bounds: None,
        priority: 0,
    }];
    if shared {
        cells.push(WorldPartitionCell {
            coord: [8, 0, 0],
            scene: other,
            ..cells[0]
        });
    }
    world.insert_resource(WorldPartitionGrid {
        cell_size: 10.,
        load_radius: 1.,
        unload_radius: 5.,
        cells,
        ..Default::default()
    });
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform::from_xyz(5., 1., 1.),
        ))
        .id();
    (app, source, detail, proxy)
}

fn move_source_x(app: &mut App, source: nara_ecs::Entity, x: f32) {
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .translation
        .x = x;
    app.update_with_delta(Duration::from_millis(20)).unwrap();
}

#[test]
fn hlod_cluster_and_self_alias_preserve_the_hysteresis_band() {
    for alias in [false, true] {
        let (mut app, source, detail, proxy) = layered_grid(!alias, alias);
        let first = until(&mut app, |a| chunk_instance(a, detail));
        for x in [10.99, 11.01, 10.99, 14.99, 15.] {
            move_source_x(&mut app, source, x);
            assert_eq!(chunk_instance(&app, detail), Some(first));
            assert_eq!(
                app.world()
                    .resource::<WorldPartitionState>()
                    .pending_chunks(app.world().resource::<SceneManager>()),
                0
            );
            assert!(chunk_instance(&app, proxy).is_none());
        }
        move_source_x(&mut app, source, 15.01);
        if !alias {
            until(&mut app, |a| chunk_instance(a, proxy));
        }
        for x in [14.99, 15.01, 11.01] {
            move_source_x(&mut app, source, x);
            assert!(chunk_instance(&app, detail).is_none());
        }
        move_source_x(&mut app, source, 10.99);
        assert_ne!(until(&mut app, |a| chunk_instance(a, detail)), first);
    }
}

#[test]
fn critical_pressure_releases_detail_without_proxy_admission() {
    let (mut app, source, detail, proxy) = layered_grid(false, false);
    until(&mut app, |a| chunk_instance(a, detail));
    let ledger: nara_asset::MemoryLedgerResource =
        nara_core::MemoryLedger::new(nara_core::MemoryCeilingProfile::Custom {
            cpu_linear_cap_bytes: 100,
            gpu_resident_cap_bytes: 100,
        })
        .into();
    let _charge = ledger.record_unbounded(nara_core::MemoryDomain::CpuSceneStaging, 95);
    app.world_mut().unwrap().insert_resource(ledger);
    move_source_x(&mut app, source, 16.);
    let state = app.world().resource::<WorldPartitionState>();
    assert!(state.instance(detail).is_none() && state.instance(proxy).is_none());
    assert_eq!(state.preload_count(), 0);
}

#[test]
fn display_handoff_never_runs_two_layers_even_with_a_full_byte_budget() {
    use nara_app::CoreStage;
    let (mut app, source, detail, proxy) = layered_grid(false, false);
    for stage in [
        CoreStage::PreUpdate,
        CoreStage::FixedUpdate,
        CoreStage::Update,
    ] {
        app.add_systems(stage, |members: nara_ecs::Query<&SceneMember>| {
            assert!(members.iter().count() <= 2)
        })
        .unwrap();
    }
    let mut state = app
        .world_mut()
        .unwrap()
        .resource_mut::<WorldPartitionState>();
    state.set_streaming_limits(None, None, Some(100));
    state.set_streaming_resources(
        1,
        [(detail, 100), (proxy, 10)].map(|(scene, bytes)| {
            let mut row = WorldPartitionState::resource_account(
                AssetProductRef::primary(scene),
                nara_asset::AssetVersion::ZERO,
            );
            row.gpu_allocated_page_bytes = bytes;
            row.owner_partitions
                .push(nara_scene::RegionId::new(scene, [0; 3]));
            row
        }),
    );
    for (x, scene) in [(5., detail), (16., proxy), (5., detail)] {
        let deadline = Instant::now() + Duration::from_secs(5);
        while chunk_instance(&app, scene).is_none() {
            move_source_x(&mut app, source, x);
            assert!(Instant::now() < deadline);
        }
    }
}

#[test]
fn volume_pin_on_cluster_proxy_is_visible_in_each_child_snapshot() {
    let (mut app, source, _, proxy) = layered_grid(true, false);
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(source).unwrap().translation.x = 40.;
    world.spawn((
        StreamingVolume3d {
            scenes: vec![proxy],
            ..Default::default()
        },
        Transform::from_xyz(40., 1., 1.),
    ));
    until(&mut app, |a| chunk_instance(a, proxy));
    let w = app.world();
    let snapshot = w
        .resource::<WorldPartitionState>()
        .residency_snapshot(w.resource::<SceneManager>())
        .unwrap();
    assert_eq!(snapshot.pinned_cells().count(), 2);
    assert!(
        snapshot
            .pinned_cells()
            .all(|row| row.activation.is_some_and(|k| k.region.scene == proxy))
    );
}
