use nara_core::Vec2;
use nara_ecs::{Component, World};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, ComponentValue, FieldScope, RuntimeAccessError,
    RuntimeAccessOperation, RuntimeAccessRegistrationError, RuntimeCapabilities,
    RuntimeComponentPermissions, Schema,
};

#[derive(Component, Schema)]
#[schema(id = "game.Tuning", version = 1)]
struct Tuning {
    speed: u32,
    speed_max: u32,
    #[schema(read_only)]
    offset: Vec2,
}

#[test]
fn field_allowlists_match_complete_paths() {
    let mut world = World::new();
    let entity = world
        .spawn(Tuning {
            speed: 1,
            speed_max: 10,
            offset: Vec2::ZERO,
        })
        .id();
    let component = ComponentTypeId::try_new(Tuning::COMPONENT_ID).unwrap();
    let speed: ComponentFieldPath = "speed".parse().unwrap();
    let speed_max = "speed_max".parse().unwrap();
    let mut capabilities = RuntimeCapabilities::default();
    capabilities
        .register::<Tuning>(
            RuntimeComponentPermissions::default()
                .with_read(FieldScope::AllowList([speed.clone()].into()))
                .with_write(FieldScope::AllowList([speed].into())),
        )
        .unwrap();

    assert_eq!(
        capabilities.read_component(&world, entity, &component),
        Ok(ComponentValue::map([("speed", ComponentValue::U64(1))]))
    );
    assert_eq!(
        capabilities.read_field(&world, entity, &component, &speed_max),
        Err(RuntimeAccessError::Unauthorized {
            component: component.clone(),
            operation: RuntimeAccessOperation::Read,
        })
    );
    assert_eq!(
        capabilities.write_field(
            &mut world,
            entity,
            &component,
            &speed_max,
            ComponentValue::U64(5)
        ),
        Err(RuntimeAccessError::Unauthorized {
            component,
            operation: RuntimeAccessOperation::Write,
        })
    );
    assert_eq!(world.get::<Tuning>(entity).unwrap().speed_max, 10);
}

#[test]
fn a_read_only_field_protects_its_nested_paths() {
    let mut capabilities = RuntimeCapabilities::default();
    let component = ComponentTypeId::try_new(Tuning::COMPONENT_ID).unwrap();
    let path: ComponentFieldPath = "offset.x".parse().unwrap();
    let read_only = RuntimeAccessError::ReadOnlyField {
        component: component.clone(),
        path: path.clone(),
    };
    assert!(matches!(
        capabilities.register::<Tuning>(RuntimeComponentPermissions::write_fields([path.clone()])),
        Err(RuntimeAccessRegistrationError::Access(error)) if error == read_only
    ));

    capabilities
        .register::<Tuning>(RuntimeComponentPermissions::full())
        .unwrap();
    let mut world = World::new();
    let entity = world
        .spawn(Tuning {
            speed: 1,
            speed_max: 10,
            offset: Vec2::ZERO,
        })
        .id();
    assert_eq!(
        capabilities.write_field(
            &mut world,
            entity,
            &component,
            &path,
            ComponentValue::f64(1.0).unwrap()
        ),
        Err(read_only)
    );
    assert_eq!(world.get::<Tuning>(entity).unwrap().offset, Vec2::ZERO);
}
