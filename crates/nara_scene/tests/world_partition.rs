#![cfg(all(feature = "runtime", feature = "cook"))]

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
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
use nara_scene::{
    FloatingOrigin3d, SceneLoadState, SceneManager, SceneMember, ScenePlugin, StreamingSource3d,
    StreamingVolume3d, StreamingVolumeShape3d, WorldOriginOffset3d, WorldPartitionCell,
    WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource, WorldPartitionPlugin,
    WorldPartitionState,
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    cook::cook_flattened_scene,
    spatial::{GlobalTransform3d, Spatial3dPlugin, Transform3d},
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
            coord: IVec3::ZERO,
            scene: cell,
            bounds: None,
            priority: 1,
        }],
        ..Default::default()
    };
    setup.set(&grid).unwrap();
    let mut document = SceneDocument::new(id(4).parse().unwrap());
    document.entities.push(setup);
    let output = cook_flattened_scene(&document, &catalog()).unwrap();
    assert!(output.asset_dependencies.is_empty());
    assert_eq!(
        output.deferred_asset_dependencies,
        [
            AssetProductRef::primary(cell),
            AssetProductRef::primary(volume)
        ]
    );
    grid.unload_radius = grid.load_radius;
    assert!(document.entities[0].set(&grid).is_err());
}

fn partition_app<const N: usize>(scenes: [AssetId; N]) -> App {
    let schemas = catalog();
    let bytes = scenes.map(|scene| {
        let mut root = SceneEntity::new(id(20).parse().unwrap(), "Chunk root");
        root.set(&Transform3d::from_xyz(50_000.5, 1.0, 0.0))
            .unwrap();
        let mut child = SceneEntity::new(id(21).parse().unwrap(), "Chunk child");
        child.parent = Some(root.id);
        child.set(&Transform3d::from_xyz(1.0, 2.0, 3.0)).unwrap();
        let mut document = SceneDocument::new(scene.to_string().parse().unwrap());
        document.entities.extend([root, child]);
        cook_flattened_scene(&document, &schemas).unwrap().bytes
    });
    let inputs = std::array::from_fn::<_, N, _>(|i| {
        NpakInput::new(
            scenes[i],
            NpakEntryKind::Scene,
            &bytes[i],
            NpakCompression::None,
        )
    });
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        Spatial3dPlugin,
        WorldPartitionPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    app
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
                coord: [5000, 0, 0],
                scene: scenes[i],
                bounds: None,
                priority: i as i32,
            })
            .to_vec(),
    });
    let anchor = world
        .spawn((FloatingOrigin3d, Transform3d::from_xyz(25_000.0, 0.0, 0.0)))
        .id();
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform3d::from_xyz(50_001.0, 0.0, 0.0),
        ))
        .id();
    world.spawn((
        StreamingVolume3d {
            shape: StreamingVolumeShape3d::Sphere { radius: 4.0 },
            exit_margin: 2.0,
            scenes: vec![scenes[2]],
        },
        Transform3d::from_xyz(50_000.0, 0.0, 0.0),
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
        .get_mut::<Transform3d>(anchor)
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
    for pair in entities.chunks_exact(2) {
        let root = world
            .get::<GlobalTransform3d>(pair[0])
            .unwrap()
            .translation();
        let child = world
            .get::<GlobalTransform3d>(pair[1])
            .unwrap()
            .translation();
        assert_eq!(root, Vec3::new(0.5, 1.0, 0.0));
        assert_eq!(child, Vec3::new(1.5, 3.0, 3.0));
    }
    for x in [3.9, 4.1, 3.95, 5.9, -1.9, -2.1, -1.95, -3.9] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(source)
            .unwrap()
            .translation
            .x = x;
        tick(&mut app);
        assert_eq!(scenes.map(|scene| ready(&app, scene)), active);
    }
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(source)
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
    use bevy_ecs::prelude::{Messages, Resource};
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
                    .remove::<Transform3d>();
            }
        });
    world.spawn(WorldPartitionGridSource {
        cells: vec![WorldPartitionCellSource {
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
    world.spawn((FloatingOrigin3d, Transform3d::from_xyz(50_000.0, 0.0, 0.0)));
    let source = world
        .spawn((
            StreamingSource3d::default(),
            Transform3d::from_xyz(50_001.0, 0.0, 0.0),
        ))
        .id();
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
    world.get_mut::<Transform3d>(source).unwrap().translation.x = -10.0;
    app.update_with_delta(Duration::ZERO).unwrap();

    app.world_mut().unwrap().resource_mut::<RejectChunk>().0 = false;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(source)
        .unwrap()
        .translation
        .x = 1.0;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        if let Some(instance) = world.resource::<WorldPartitionState>().instance(scene)
            && let Some(entities) = manager.entities(instance)
        {
            assert_ne!(instance, failed);
            assert_eq!(entities.len(), 2);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "partition activation did not recover"
        );
        std::thread::yield_now();
    }
}
