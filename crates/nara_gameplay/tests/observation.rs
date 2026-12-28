#![cfg(feature = "runtime")]
use nara_app::{App, CoreStage};
use nara_ecs::{IntoScheduleConfigs, ResMut};
use nara_gameplay::{fixture::*, *};
use nara_reflect::{
    ComponentTypeId, ComponentValue, RuntimeAccessError, RuntimeAccessOperation,
    RuntimeCapabilities, Schema, component_registry,
};
use std::time::Duration;

#[test]
fn projection_is_bounded_and_observational() {
    let mut state = sample_gameplay_state();
    let actor = state.actors.values_mut().next().unwrap();
    actor.combat.activation_serial = 1;
    actor.combat.active_attack = Some(ActiveAttack {
        id: AttackId {
            source: AttackSource::Local,
            actor: actor.key,
            activation_serial: 1,
        },
        ability_id: "strike".into(),
        cursor: ActionTick(2),
        active_windows: ["swing".into()].into(),
    });
    let before = state.clone();
    #[cfg(feature = "rollback")]
    let digest = simulation_digest(&state, &sample_catalog_asset()).unwrap();
    let status = project_status(&state);
    assert_eq!(status.actor_count, 2);
    assert_eq!(status.active_ability_count, 1);
    assert_eq!(status.catalog_id, "relay");
    assert_eq!(status.digest_hex_prefix.len(), 16);
    assert_eq!(status, project_status(&state));
    assert_eq!(before, state);
    #[cfg(feature = "rollback")]
    assert_eq!(
        simulation_digest(&state, &sample_catalog_asset()).unwrap(),
        digest
    );
    state.binding.catalog_id = CatalogId("界".repeat(100));
    assert_eq!(project_status(&state).catalog_id.len(), 126);
}
#[test]
fn registered_view_follows_fixed_simulation_and_denies_all_mutations() {
    let mut app = App::new();
    app.insert_resource(GameplayRuntime::new(sample_catalog_asset()))
        .unwrap()
        .insert_resource(sample_gameplay_state())
        .unwrap()
        .add_plugin(GameplayPlugin)
        .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|mut state: ResMut<GameplayState>| state.sim_tick = SimTick(11))
            .in_set(GameplaySet::Simulate),
    )
    .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(GameplayStatus::default())
        .id();
    app.step_fixed_simulation(Duration::from_millis(16))
        .unwrap();
    let world = app.world_mut().unwrap();
    let id = ComponentTypeId::try_new(GameplayStatus::COMPONENT_ID).unwrap();
    assert!(
        component_registry(world)
            .unwrap()
            .components()
            .iter()
            .any(|s| s.id() == &id)
    );
    let registry = world.resource::<RuntimeCapabilities>().clone();
    let view = registry.read_component(world, entity, &id).unwrap();
    let path = "sim_tick".parse().unwrap();
    assert_eq!(
        registry.read_field(world, entity, &id, &path).unwrap(),
        ComponentValue::U64(11)
    );
    let denied = |operation| RuntimeAccessError::Unauthorized {
        component: id.clone(),
        operation,
    };
    assert_eq!(
        registry.write_field(world, entity, &id, &path, ComponentValue::U64(12)),
        Err(denied(RuntimeAccessOperation::Write))
    );
    let empty = world.spawn_empty().id();
    assert_eq!(
        registry.insert_component(world, empty, &id, view),
        Err(denied(RuntimeAccessOperation::Insert))
    );
    assert_eq!(
        registry.remove_component(world, entity, &id),
        Err(denied(RuntimeAccessOperation::Remove))
    );
    assert_eq!(world.get::<GameplayStatus>(entity).unwrap().sim_tick, 11);
}
