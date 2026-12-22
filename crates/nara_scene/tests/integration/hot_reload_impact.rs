use std::time::Duration;

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetReloaded, AssetServer, AssetStates,
    NpakEntryKind, PreparedAsset, RuntimeAssetMode, RuntimeAssetSource,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::AssetId;
use nara_ecs::{Component, Entity, Messages, World};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
use nara_scene::{
    HotReloadInstanceDecision::{Apply, Deferred, Rejected},
    HotReloadInstancePolicy::{
        DeferUntilNextLoad, PreserveSnapshot, RebuildInstance, RefreshProductsOnly,
    },
    HotReloadRejection, HotReloadRestore, HotReloadStatePreserver, Name, SceneAsset,
    SceneHotReloadCoordinator, SceneHotReloadEvent, SceneHotReloadImpactPlan, SceneHotReloadPlugin,
    SceneInstanceId, SceneManager, ScenePlugin,
    authoring::{SceneDocument, SceneEntity},
    cook::cook_flattened_scene,
    instantiate_scene_sync, switch_scene_sync,
};

fn scene_bytes(name: &str) -> Vec<u8> {
    let mut document = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
    document.entities.push(SceneEntity::new(
        "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap(),
        name,
    ));
    cook_flattened_scene(&document, &ComponentSchemaCatalog::default())
        .unwrap()
        .bytes
}

fn setup() -> (App, AssetId) {
    let scene = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_id_path(scene), scene_bytes("old"))
        .unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SceneHotReloadPlugin::default(),
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(scene, NpakEntryKind::Scene)],
    ))
    .unwrap();
    app.initialize_simulation().unwrap();
    (app, scene)
}

fn root(world: &World, instance: SceneInstanceId) -> Entity {
    *world
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap()
        .values()
        .next()
        .unwrap()
}

fn additive(world: &mut World, scene: AssetId) -> SceneInstanceId {
    instantiate_scene_sync(world, scene, Default::default())
        .unwrap()
        .instance
}

fn publish(world: &mut World, scene: AssetId, asset: SceneAsset) -> AssetReloaded {
    let reference = AssetProductRef::primary(scene);
    let handle = world
        .resource::<AssetServer>()
        .get_product_handle::<SceneAsset>(reference)
        .unwrap();
    PreparedAsset::from_value(asset)
        .publish(world, handle)
        .unwrap();
    AssetReloaded {
        reference,
        handle: handle.id(),
        version: world
            .resource::<AssetStates>()
            .version(handle.id())
            .unwrap(),
    }
}

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
struct Health(u32);

struct Encounter {
    boss_active: bool,
}

impl HotReloadStatePreserver for Encounter {
    fn validate(
        &self,
        _: &World,
        _: SceneInstanceId,
        _: &SceneAsset,
        _: u64,
    ) -> Result<(), HotReloadRejection> {
        if self.boss_active {
            return Err(HotReloadRejection("boss encounter active".into()));
        }
        Ok(())
    }

    fn capture(&self, world: &World, instance: SceneInstanceId) -> HotReloadRestore {
        assert!(!self.boss_active);
        let health = *world.get::<Health>(root(world, instance)).unwrap();
        Box::new(move |world, replacement| {
            let entity = root(world, replacement);
            world.entity_mut(entity).insert(health);
        })
    }
}

#[test]
fn one_candidate_rebuilds_preserves_refreshes_defers_and_rejects_independently() {
    let (mut app, scene) = setup();
    let world = app.world_mut().unwrap();
    let a = switch_scene_sync(world, scene).unwrap();
    let [b, c, d, e] = std::array::from_fn(|_| additive(world, scene));
    let [old_a, old_b, old_c, old_d, old_e] = [a, b, c, d, e].map(|id| root(world, id));
    for (entity, hp) in [
        (old_a, 10),
        (old_b, 20),
        (old_c, 30),
        (old_d, 40),
        (old_e, 50),
    ] {
        world.entity_mut(entity).insert(Health(hp));
    }
    let mut coordinator = world.resource_mut::<SceneHotReloadCoordinator>();
    coordinator.set_policy(a, RebuildInstance);
    coordinator.set_preserver(b, Encounter { boss_active: true });
    coordinator.set_preserver(c, Encounter { boss_active: false });
    coordinator.set_policy(d, DeferUntilNextLoad);
    coordinator.set_policy(e, RefreshProductsOnly);

    let candidate = SceneAsset::from_cooked(scene_bytes("new")).unwrap();
    let event = publish(world, scene, candidate.clone());
    let revision = event.version.raw();
    let plan = world
        .resource::<SceneHotReloadCoordinator>()
        .plan_hot_reload_impact(world, scene, revision, &candidate);
    assert_eq!(
        plan,
        SceneHotReloadImpactPlan {
            scene_id: scene,
            candidate_revision: revision,
            decisions: vec![
                Apply {
                    instance: a,
                    policy: RebuildInstance
                },
                Rejected {
                    instance: b,
                    reason: "boss encounter active".into()
                },
                Apply {
                    instance: c,
                    policy: PreserveSnapshot
                },
                Deferred {
                    instance: d,
                    pending_revision: revision
                },
                Apply {
                    instance: e,
                    policy: RefreshProductsOnly
                },
            ],
        }
    );
    assert_eq!(root(world, a), old_a);
    assert_eq!(root(world, c), old_c);
    assert_eq!(
        world
            .resource::<SceneHotReloadCoordinator>()
            .pending_revision(d),
        None
    );
    let mut cursor = world
        .resource::<Messages<SceneHotReloadEvent>>()
        .get_cursor();
    world.trigger(event);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let coordinator = world.resource::<SceneHotReloadCoordinator>();
    assert_eq!(coordinator.last_plan(scene), Some(&plan));
    assert_eq!(coordinator.pending_revision(d), Some(revision));
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.ready_instances().count(), 5);
    assert!(manager.state(a).is_none() && manager.state(c).is_none());
    assert!(world.get_entity(old_a).is_err() && world.get_entity(old_c).is_err());
    let new_a = manager.main_instance().unwrap();
    assert_ne!(new_a, a);
    assert!(world.get::<Health>(root(world, new_a)).is_none());
    let events = cursor
        .read(world.resource::<Messages<SceneHotReloadEvent>>())
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 3);
    assert!(events.iter().any(|event| matches!(event,
        SceneHotReloadEvent::Failed { instance, message, .. } if *instance == b && message == "boss encounter active"
    )));
    let new_c = events
        .iter()
        .find_map(|event| match event {
            SceneHotReloadEvent::Applied {
                previous, instance, ..
            } if *previous == c => Some(*instance),
            _ => None,
        })
        .unwrap();
    assert_ne!(new_a, new_c);
    assert_eq!(world.get::<Health>(root(world, new_c)), Some(&Health(30)));
    for id in [new_a, new_c] {
        assert_eq!(world.get::<Name>(root(world, id)).unwrap().as_str(), "new");
    }
    for (id, entity, hp) in [(b, old_b, 20), (d, old_d, 40), (e, old_e, 50)] {
        assert_eq!(root(world, id), entity);
        assert_eq!(world.get::<Name>(entity).unwrap().as_str(), "old");
        assert_eq!(world.get::<Health>(entity), Some(&Health(hp)));
    }
    let next = additive(world, scene);
    assert_eq!(
        world.get::<Name>(root(world, next)).unwrap().as_str(),
        "new"
    );
    world.resource_mut::<SceneManager>().despawn_scene(d);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<SceneHotReloadCoordinator>()
            .pending_revision(d),
        None
    );
}

#[test]
fn additive_only_reloads_follow_the_replacement_and_leave_unregistered_siblings_alone() {
    let (mut app, scene) = setup();
    let world = app.world_mut().unwrap();
    let original = additive(world, scene);
    let passive = additive(world, scene);
    let untouched = root(world, passive);
    world
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(original, RebuildInstance);
    let mut previous = original;
    for name in ["new", "newer"] {
        let world = app.world_mut().unwrap();
        let event = publish(
            world,
            scene,
            SceneAsset::from_cooked(scene_bytes(name)).unwrap(),
        );
        world.trigger(event);
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let manager = world.resource::<SceneManager>();
        assert_eq!(manager.main_instance(), None);
        assert_eq!(manager.ready_instances().count(), 2);
        assert!(manager.state(previous).is_none());
        assert_eq!(root(world, passive), untouched);
        previous = manager
            .ready_instances()
            .find(|&(id, _)| id != passive)
            .unwrap()
            .0;
        assert_eq!(
            world.get::<Name>(root(world, previous)).unwrap().as_str(),
            name
        );
    }
}

#[test]
fn a_queued_reload_keeps_surviving_consumers_without_targeting_the_new_main() {
    let (mut app, scene) = setup();
    let world = app.world_mut().unwrap();
    let outgoing = switch_scene_sync(world, scene).unwrap();
    let survivor = additive(world, scene);
    world
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(survivor, RebuildInstance);
    let candidate = SceneAsset::from_cooked(scene_bytes("new")).unwrap();
    let event = publish(world, scene, candidate);
    world.trigger(event);
    let incoming = switch_scene_sync(world, scene).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(incoming));
    assert!(manager.state(outgoing).is_none());
    assert!(manager.state(survivor).is_none());
    let plan = world
        .resource::<SceneHotReloadCoordinator>()
        .last_plan(scene)
        .unwrap();
    assert_eq!(
        plan.decisions,
        [Apply {
            instance: survivor,
            policy: RebuildInstance,
        }]
    );
    let (replacement, _) = manager
        .ready_instances()
        .find(|&(id, _)| id != incoming)
        .unwrap();
    assert_eq!(
        world
            .get::<Name>(root(world, replacement))
            .unwrap()
            .as_str(),
        "new"
    );
}

#[test]
fn preserver_checks_the_prepared_candidate_in_preview_and_apply() {
    struct NeedsRoot;

    impl HotReloadStatePreserver for NeedsRoot {
        fn validate(
            &self,
            _: &World,
            _: SceneInstanceId,
            candidate: &SceneAsset,
            _: u64,
        ) -> Result<(), HotReloadRejection> {
            let scene = nara_scene::cooked::CookedScene::parse(candidate.bytes()).unwrap();
            if scene.entity_count() == 0 {
                return Err(HotReloadRejection("missing root".into()));
            }
            Ok(())
        }

        fn capture(&self, _: &World, _: SceneInstanceId) -> HotReloadRestore {
            panic!("a rejected candidate cannot capture state")
        }
    }

    let (mut app, scene) = setup();
    let world = app.world_mut().unwrap();
    world.insert_resource(SceneHotReloadPlugin::default().with_candidate(|_, _, _| {
        let empty = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
        let cooked = cook_flattened_scene(&empty, &ComponentSchemaCatalog::default()).unwrap();
        Ok(SceneAsset::from_cooked(cooked.bytes).unwrap())
    }));
    let instance = switch_scene_sync(world, scene).unwrap();
    world
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_preserver(instance, NeedsRoot);
    let candidate = SceneAsset::from_cooked(scene_bytes("new")).unwrap();
    let event = publish(world, scene, candidate.clone());
    let preview = world
        .resource::<SceneHotReloadCoordinator>()
        .plan_hot_reload_impact(world, scene, event.version.raw(), &candidate);
    assert_eq!(
        preview.decisions,
        [Rejected {
            instance,
            reason: "missing root".into(),
        }]
    );
    world.trigger(event);
    app.update_with_delta(Duration::ZERO).unwrap();
    let coordinator = app.world().resource::<SceneHotReloadCoordinator>();
    assert_eq!(coordinator.last_plan(scene), Some(&preview));
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(instance)
    );
}

#[test]
fn camera_source_survives_paused_reload_and_pipeline_change() {
    use nara_scene::components::CameraSource;
    let (mut app, scene) = setup();
    let world = app.world_mut().unwrap();
    let mut instance = additive(world, scene);
    world
        .resource_mut::<SceneHotReloadCoordinator>()
        .set_policy(instance, RebuildInstance);
    for camera in [
        CameraSource {
            orthographic_height: Some(120.),
            ..CameraSource::flat_2d()
        },
        CameraSource {
            far: Some(240.),
            exposure: 2.,
            ..CameraSource::pbr_3d()
        },
    ] {
        let mut doc = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
        let mut row = SceneEntity::new(
            "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap(),
            "lens",
        );
        row.set(&camera).unwrap();
        doc.entities.push(row);
        let bytes = cook_flattened_scene(&doc, &ComponentSchemaCatalog::default())
            .unwrap()
            .bytes;
        let world = app.world_mut().unwrap();
        let event = publish(world, scene, SceneAsset::from_cooked(bytes).unwrap());
        world.trigger(event);
        app.update_with_delta(Duration::ZERO).unwrap();
        let manager = app.world().resource::<SceneManager>();
        assert!(manager.state(instance).is_none());
        instance = manager.ready_instances().next().unwrap().0;
        assert_eq!(
            app.world().get::<CameraSource>(root(app.world(), instance)),
            Some(&camera)
        );
    }
}
