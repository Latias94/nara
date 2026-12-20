use super::*;
use nara_asset::{
    AssetAppExt, AssetEvents, AssetPlugin, AssetProductRef, AssetStates, Assets, RuntimeAssetMode,
    RuntimeAssetSource, evict_runtime_asset, is_runtime_asset_resident, load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
use nara_scene::{
    SceneAsset, SceneManager, ScenePlugin,
    authoring::{SceneDocument, SceneEntity},
    cook::cook_flattened_scene,
    switch_scene_sync,
};

#[test]
fn asset_scene() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let id = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
    let mut doc = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
    let root = "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap();
    doc.entities.push(SceneEntity::new(root, "Sector"));
    for i in 2..=16 {
        let mut child = SceneEntity::new(
            format!("4f99b200-2a5e-4872-8d3d-{i:012}").parse().unwrap(),
            "Prop",
        );
        child.parent = Some(root);
        doc.entities.push(child);
    }
    let bytes = cook_flattened_scene(&doc, &ComponentSchemaCatalog::default())
        .unwrap()
        .bytes;
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        MemoryAssetSource::new(),
    ))
    .unwrap();
    step(&mut app);
    let baseline = app.world().entity_count();
    let mut cycle = || {
        let mut files = MemoryAssetSource::new();
        files.insert(&asset_id_path(id), bytes.clone()).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Cooked,
            files,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<SceneAsset>(world, id).unwrap();
        let instance = switch_scene_sync(world, id).unwrap();
        assert_eq!(
            world
                .resource::<SceneManager>()
                .entities(instance)
                .unwrap()
                .len(),
            16
        );
        assert!(is_runtime_asset_resident(world, handle.id()));
        world.resource_mut::<SceneManager>().despawn_scene(instance);
        step(&mut app);
        let world = app.world_mut().unwrap();
        assert_eq!(world.entity_count(), baseline);
        assert_eq!(
            world.resource::<SceneManager>().ready_instances().count(),
            0
        );
        assert!(
            evict_runtime_asset::<SceneAsset>(world, AssetProductRef::primary(id))
                .unwrap()
                .is_some()
        );
        assert!(world.resource::<Assets<SceneAsset>>().is_empty());
        assert!(!is_runtime_asset_resident(world, handle.id()));
        // Eviction retains one versioned tombstone so the same ID can reload.
        assert_eq!(world.resource::<AssetStates>().len(), 1);
        let events = world.resource_mut::<AssetEvents>().drain();
        assert_eq!(events.len(), 2);
        step(&mut app);
    };
    for _ in 0..20 {
        cycle();
    }
    // Each cold mount owns its source, decoded scene and sixteen spawned entities.
    bench.steady("asset_scene", 10, 1520, 90, &mut cycle);
    bench.soak("asset_scene", 300, cycle);
}
