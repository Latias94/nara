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

#[derive(Schema)]
#[schema(id = "game.Interval", version = 1)]
struct Bounds {
    min: u64,
    max: u64,
}

#[derive(Component)]
struct Interval(Bounds, std::sync::atomic::AtomicUsize);

impl Schema for Interval {
    const COMPONENT_ID: &'static str = Bounds::COMPONENT_ID;
    fn type_schema() -> Result<nara_reflect::TypeSchema, nara_reflect::ComponentCodecError> {
        Ok(Bounds::type_schema()?.with_value_validator(|_, value| {
            if value.field("min")?.as_u64() > value.field("max")?.as_u64() {
                return Err(nara_reflect::ComponentCodecError::Message(format!(
                    "reversed interval, max was {:?}",
                    value.field("max")?
                )));
            }
            Ok(())
        }))
    }
    fn encode_component(&self) -> Result<ComponentValue, nara_reflect::ComponentCodecError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.encode_component()
    }
    fn decode_component(
        value: nara_reflect::ComponentValueRef<'_>,
    ) -> Result<Self, nara_reflect::ComponentCodecError> {
        nara_reflect::validate_component_value(&Self::type_schema()?, value)?;
        Ok(Self(Bounds::decode_component(value)?, Default::default()))
    }
}

#[derive(Component, Schema)]
#[schema(id = "game.Local", version = 1)]
struct Local {
    amount: u32,
    #[schema(skip)]
    native: u32,
}

#[test]
fn rejected_field_write_preserves_the_previous_staged_candidate() {
    let component = Interval(Bounds { min: 1, max: 5 }, Default::default());
    let schema = Interval::type_schema().unwrap();
    let mut staged = None;
    let mut prepare = |name: &str, value| {
        component.prepare_field_write(
            &name.parse().unwrap(),
            ComponentValue::U64(value),
            &schema,
            &mut staged,
        )
    };
    assert!(prepare("max", 10).unwrap().is_some());
    assert!(prepare("min", 11).is_err());
    assert!(prepare("min", 9).unwrap().is_some());
    let candidate = staged.unwrap();
    assert_eq!(candidate.field("max").unwrap().as_u64(), Some(10));
    assert_eq!(candidate.field("min").unwrap().as_u64(), Some(9));
}

#[test]
fn transaction_validates_final_handwritten_candidate_and_preserves_native_fields() {
    let mut world = World::new();
    let entity = world
        .spawn((
            Interval(Bounds { min: 1, max: 5 }, Default::default()),
            Local {
                amount: 2,
                native: 42,
            },
        ))
        .id();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Interval>(RuntimeComponentPermissions::read_write())
        .unwrap();
    caps.register::<Local>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let id = ComponentTypeId::new(Interval::COMPONENT_ID);
    let local = ComponentTypeId::new(Local::COMPONENT_ID);
    let min = "min".parse().unwrap();
    let max = "max".parse().unwrap();
    let amount = "amount".parse().unwrap();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &local, &amount, ComponentValue::U64(4))
        .unwrap();
    tx.write_field(entity, &id, &min, ComponentValue::U64(8))
        .unwrap();
    tx.write_field(entity, &id, &max, ComponentValue::U64(7))
        .unwrap();
    assert_eq!(tx.commit().unwrap_err().index, 2);
    assert_eq!(world.get::<Local>(entity).unwrap().amount, 2);
    assert_eq!(
        world
            .get::<Interval>(entity)
            .unwrap()
            .1
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &min, ComponentValue::U64(8))
        .unwrap();
    tx.write_field(entity, &local, &amount, ComponentValue::U64(4))
        .unwrap();
    tx.write_field(entity, &id, &max, ComponentValue::U64(10))
        .unwrap();
    let undo = tx.commit().unwrap();
    let bounds = &world.get::<Interval>(entity).unwrap().0;
    assert_eq!((bounds.min, bounds.max), (8, 10));
    let current = world.get::<Local>(entity).unwrap();
    assert_eq!((current.amount, current.native), (4, 42));
    undo.replay(&caps, &mut world).unwrap();
    let bounds = &world.get::<Interval>(entity).unwrap().0;
    assert_eq!((bounds.min, bounds.max), (1, 5));
    assert_eq!(world.get::<Local>(entity).unwrap().native, 42);
}

#[test]
fn write_only_transaction_is_atomic_and_undo_rechecks_current_permissions() {
    let mut world = World::new();
    let entity = world
        .spawn(Tuning {
            speed: 1,
            speed_max: 10,
            offset: Vec2::ZERO,
        })
        .id();
    let id = ComponentTypeId::new(Tuning::COMPONENT_ID);
    let path: ComponentFieldPath = "speed".parse().unwrap();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Tuning>(RuntimeComponentPermissions::write_fields([path.clone()]))
        .unwrap();
    for (field, value) in [
        ("speed_max", ComponentValue::U64(4)),
        ("speed", ComponentValue::Bool(true)),
    ] {
        let mut tx = caps.begin_transaction(&mut world);
        tx.write_field(entity, &id, &path, ComponentValue::U64(2))
            .unwrap();
        let error = tx
            .write_field(entity, &id, &field.parse().unwrap(), value)
            .unwrap_err();
        assert_eq!(error.index, 1);
        assert_eq!(tx.commit().unwrap_err(), error);
        assert_eq!(world.get::<Tuning>(entity).unwrap().speed, 1);
    }
    world.clear_trackers();
    let mut tx = caps.begin_transaction(&mut world);
    assert!(
        !tx.write_field(entity, &id, &path, ComponentValue::U64(1))
            .unwrap()
    );
    assert!(tx.commit().unwrap().is_empty());
    use nara_ecs::DetectChanges;
    assert!(
        !world
            .entity(entity)
            .get_ref::<Tuning>()
            .unwrap()
            .is_changed()
    );
    let mut tx = caps.begin_transaction(&mut world);
    for value in [2, 3] {
        assert!(
            tx.write_field(entity, &id, &path, ComponentValue::U64(value))
                .unwrap()
        );
    }
    let undo = tx.commit().unwrap();
    assert!(matches!(
        caps.read_field(&world, entity, &id, &path),
        Err(RuntimeAccessError::Unauthorized { .. })
    ));
    let mut denied = RuntimeCapabilities::default();
    denied
        .register::<Tuning>(RuntimeComponentPermissions::read_only())
        .unwrap();
    assert!(matches!(
        undo.replay(&denied, &mut world).unwrap_err().error,
        RuntimeAccessError::Unauthorized {
            operation: RuntimeAccessOperation::Write,
            ..
        }
    ));
    assert_eq!(world.get::<Tuning>(entity).unwrap().speed, 3);
    undo.replay(&caps, &mut world).unwrap();
    assert_eq!(world.get::<Tuning>(entity).unwrap().speed, 1);
}

#[test]
fn scoped_transaction_errors_do_not_disclose_other_fields() {
    let mut world = World::new();
    let entity = world
        .spawn(Interval(Bounds { min: 1, max: 12345 }, Default::default()))
        .id();
    let id = ComponentTypeId::new(Interval::COMPONENT_ID);
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Interval>(RuntimeComponentPermissions::write_fields(["min"
        .parse()
        .unwrap()]))
        .unwrap();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(
        entity,
        &id,
        &"min".parse().unwrap(),
        ComponentValue::U64(20000),
    )
    .unwrap();
    let failure = tx.commit().unwrap_err();
    assert!(matches!(
        failure.error,
        RuntimeAccessError::Validation { .. }
    ));
    assert!(!format!("{failure:?}").contains("12345"));
}

#[test]
fn transaction_checks_declared_and_read_only_paths_on_each_write() {
    let mut world = World::new();
    let entity = world
        .spawn(Tuning {
            speed: 1,
            speed_max: 10,
            offset: Vec2::ZERO,
        })
        .id();
    let id = ComponentTypeId::new(Tuning::COMPONENT_ID);
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Tuning>(RuntimeComponentPermissions::full())
        .unwrap();
    for field in ["offset.x", "typo"] {
        let mut tx = caps.begin_transaction(&mut world);
        tx.write_field(
            entity,
            &id,
            &"speed".parse().unwrap(),
            ComponentValue::U64(2),
        )
        .unwrap();
        let path = field.parse().unwrap();
        let error = tx
            .write_field(entity, &id, &path, ComponentValue::U64(0))
            .unwrap_err();
        assert_eq!(error.index, 1);
        assert_eq!(
            error.error,
            if field == "typo" {
                RuntimeAccessError::UnknownField {
                    component: id.clone(),
                    path,
                }
            } else {
                RuntimeAccessError::ReadOnlyField {
                    component: id.clone(),
                    path,
                }
            }
        );
        assert_eq!(world.get::<Tuning>(entity).unwrap().speed, 1);
    }
}

#[test]
fn undo_budget_discards_the_entire_prefix_during_staging() {
    #[derive(Component, Schema)]
    #[schema(id = "game.Text", version = 1)]
    struct Text {
        text: String,
    }
    let mut world = World::new();
    let entity = world
        .spawn(Text {
            text: "a".repeat(4096),
        })
        .id();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Text>(RuntimeComponentPermissions::write_fields(["text"
        .parse()
        .unwrap()]))
        .unwrap();
    let mut tx = caps.begin_transaction(&mut world).with_undo_budget(6144);
    let empty = tx.undo_retained_bytes();
    for i in 0..32 {
        tx.write_field(
            entity,
            &ComponentTypeId::new(Text::COMPONENT_ID),
            &"text".parse().unwrap(),
            ComponentValue::String(format!("{i:04096}")),
        )
        .unwrap();
        assert_eq!(tx.undo_available(), i == 0);
        if i > 0 {
            assert_eq!(tx.undo_retained_bytes(), empty);
        }
    }
    let undo = tx.commit().unwrap();
    assert!(!undo.is_available());
    assert!(undo.replay(&caps, &mut world).is_err());
    assert!(world.get::<Text>(entity).unwrap().text.ends_with("31"));
    let nested = ComponentValue::Map(
        [(
            "key".into(),
            ComponentValue::List(vec![
                ComponentValue::Bytes(Vec::with_capacity(5000)),
                ComponentValue::String("b".repeat(1024)),
            ]),
        )]
        .into(),
    );
    assert!(nested.retained_bytes() >= 6027);
}

#[test]
fn direct_validation_errors_follow_scoped_transaction_policy() {
    let mut world = World::new();
    let entity = world
        .spawn(Interval(Bounds { min: 1, max: 12345 }, Default::default()))
        .id();
    let id = ComponentTypeId::new(Interval::COMPONENT_ID);
    let min: ComponentFieldPath = "min".parse().unwrap();
    for scoped in [true, false] {
        let mut caps = RuntimeCapabilities::default();
        caps.register::<Interval>(if scoped {
            RuntimeComponentPermissions::write_fields([min.clone()])
        } else {
            RuntimeComponentPermissions::read_write()
        })
        .unwrap();
        let err = caps
            .write_field(&mut world, entity, &id, &min, ComponentValue::U64(20000))
            .unwrap_err();
        assert!(matches!(err, RuntimeAccessError::Validation { .. }));
        assert_eq!(err.to_string().contains("12345"), !scoped);
    }
}

#[test]
fn erased_batch_defers_handwritten_invariants() {
    let mut world = World::new();
    let entity = world
        .spawn(Interval(Bounds { min: 1, max: 5 }, Default::default()))
        .id();
    let ops = nara_reflect::SchemaPropertyOps::of::<Interval>();
    let min: ComponentFieldPath = "min".parse().unwrap();
    ops.values(&world, entity)
        .unwrap()
        .stage_field(&min, 8u32.into(), &mut None, true)
        .unwrap();
    ops.write_fields(
        &mut world,
        entity,
        &[(min, 8u32.into()), ("max".parse().unwrap(), 9u32.into())],
    )
    .unwrap();
    let b = &world.get::<Interval>(entity).unwrap().0;
    assert_eq!((b.min, b.max), (8, 9));
}

#[test]
fn typed_structural_grants_accept_only_empty_field_sets() {
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Local>(RuntimeComponentPermissions::full())
        .unwrap();
    for op in [
        RuntimeAccessOperation::Insert,
        RuntimeAccessOperation::Remove,
    ] {
        assert!(caps.check_typed_access::<Local>(op, &[]).is_ok());
        assert!(
            caps.check_typed_access::<Local>(op, &["amount".parse().unwrap()])
                .is_err()
        );
    }
}

#[test]
fn ancestor_overwrite_guards_the_subtree_and_keeps_all_inverses() {
    #[derive(Component, Schema)]
    #[schema(id = "game.Items", version = 1)]
    struct Items {
        items: Vec<u32>,
    }
    let id = ComponentTypeId::new(Items::COMPONENT_ID);
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Items>(RuntimeComponentPermissions::read_write())
        .unwrap();
    for append in [false, true] {
        let mut world = World::new();
        let entity = world.spawn(Items { items: vec![1, 2] }).id();
        let mut tx = caps.begin_transaction(&mut world);
        tx.write_field(entity, &id, &"items[1]".parse().unwrap(), 7u32.into())
            .unwrap();
        let first = if append {
            let undo = tx.commit().unwrap();
            tx = caps.begin_transaction(&mut world);
            Some(undo)
        } else {
            None
        };
        tx.write_field(
            entity,
            &id,
            &"items".parse().unwrap(),
            ComponentValue::List(vec![]),
        )
        .unwrap();
        let last = tx.commit().unwrap();
        let undo = if let Some(mut first) = first {
            first.append(last, &caps, &world, usize::MAX);
            first
        } else {
            last
        };
        assert!(undo.is_available());
        assert!(undo.matches_current(&caps, &world).unwrap());
        world.get_mut::<Items>(entity).unwrap().items.push(5);
        assert!(!undo.matches_current(&caps, &world).unwrap());
        world.get_mut::<Items>(entity).unwrap().items.clear();
        let redo = undo.replay(&caps, &mut world).unwrap();
        assert_eq!(world.get::<Items>(entity).unwrap().items, [1, 2]);
        redo.replay(&caps, &mut world).unwrap();
        assert!(world.get::<Items>(entity).unwrap().items.is_empty());
    }
}

fn rack_with_slots(slots: &[(&str, u32)]) -> super::contracts::Rack {
    let slots = slots
        .iter()
        .map(|&(id, damage)| ComponentValue::map([("id", id.into()), ("damage", damage.into())]))
        .collect();
    let value = ComponentValue::map([("slots", ComponentValue::List(slots))]);
    super::contracts::Rack::decode_component((&value).into()).unwrap()
}

#[test]
fn appended_writes_detect_drift_when_another_key_takes_the_old_index() {
    use super::contracts::Rack;
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let a = r#"slots[key="A"].damage"#.parse().unwrap();
    let b = r#"slots[key="B"].damage"#.parse().unwrap();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let mut world = World::new();
    let entity = world.spawn(rack_with_slots(&[("A", 1), ("B", 2)])).id();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &a, 10u32.into()).unwrap();
    let mut undo = tx.commit().unwrap();

    *world.get_mut::<Rack>(entity).unwrap() = rack_with_slots(&[("B", 2), ("A", 999)]);
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &b, 20u32.into()).unwrap();
    undo.append(tx.commit().unwrap(), &caps, &world, usize::MAX);
    assert_eq!(undo.matches_current(&caps, &world), Ok(false));
    assert_eq!(caps.read_field(&world, entity, &id, &a), Ok(999u32.into()));
}

#[test]
fn appended_writes_follow_the_same_key_after_prepend() {
    use super::contracts::{Rack, loaded};
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let a = r#"slots[key="A"].damage"#.parse().unwrap();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let mut world = World::new();
    let entity = world.spawn(loaded()).id();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &a, 10u32.into()).unwrap();
    let mut undo = tx.commit().unwrap();

    *world.get_mut::<Rack>(entity).unwrap() = rack_with_slots(&[("C", 3), ("A", 10)]);
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &a, 20u32.into()).unwrap();
    undo.append(tx.commit().unwrap(), &caps, &world, usize::MAX);
    assert_eq!(undo.matches_current(&caps, &world), Ok(true));
    undo.replay(&caps, &mut world).unwrap();
    assert_eq!(
        world
            .get::<Rack>(entity)
            .unwrap()
            .encode_component()
            .unwrap(),
        rack_with_slots(&[("C", 3), ("A", 1)])
            .encode_component()
            .unwrap()
    );
}

#[test]
fn appended_index_and_key_writes_share_one_guard() {
    use super::contracts::{Rack, loaded};
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let index: ComponentFieldPath = "slots[0].damage".parse().unwrap();
    let key: ComponentFieldPath = r#"slots[key="A"].damage"#.parse().unwrap();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let mut world = World::new();
    let entity = world.spawn(loaded()).id();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &index, 2u32.into()).unwrap();
    let mut undo = tx.commit().unwrap();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &key, 3u32.into()).unwrap();
    undo.append(tx.commit().unwrap(), &caps, &world, usize::MAX);
    assert!(undo.is_available());
    assert_eq!(undo.matches_current(&caps, &world), Ok(true));
    assert_eq!(caps.read_field(&world, entity, &id, &key), Ok(3u32.into()));
    let redo = undo.replay(&caps, &mut world).unwrap();
    assert_eq!(caps.read_field(&world, entity, &id, &key), Ok(1u32.into()));
    assert_eq!(redo.matches_current(&caps, &world), Ok(true));
    redo.replay(&caps, &mut world).unwrap();
    assert_eq!(
        caps.read_field(&world, entity, &id, &index),
        Ok(3u32.into())
    );
}

#[test]
fn indexed_replacement_covers_keyed_descendant_before_undo() {
    use super::contracts::{Rack, loaded};
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let key: ComponentFieldPath = r#"slots[key="A"].damage"#.parse().unwrap();
    let slot: ComponentFieldPath = "slots[0]".parse().unwrap();
    let replacement = ComponentValue::map([("id", "B".into()), ("damage", 9u32.into())]);
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(
        RuntimeComponentPermissions::default()
            .with_write(FieldScope::AllowList([key.clone(), slot.clone()].into())),
    )
    .unwrap();
    for append in [false, true] {
        let mut world = World::new();
        let entity = world.spawn(loaded()).id();
        let mut tx = caps.begin_transaction(&mut world);
        tx.write_field(entity, &id, &key, 2u32.into()).unwrap();
        let first = if append {
            let undo = tx.commit().unwrap();
            tx = caps.begin_transaction(&mut world);
            Some(undo)
        } else {
            None
        };
        tx.write_field(entity, &id, &slot, replacement.clone())
            .unwrap();
        let last = tx.commit().unwrap();
        let undo = if let Some(mut first) = first {
            first.append(last, &caps, &world, usize::MAX);
            first
        } else {
            last
        };
        assert!(undo.is_available());
        assert_eq!(undo.matches_current(&caps, &world), Ok(true));
        assert_eq!(
            world.get::<Rack>(entity).unwrap().get_field(&slot).unwrap(),
            replacement
        );
        let redo = undo.replay(&caps, &mut world).unwrap();
        assert_eq!(
            world
                .get::<Rack>(entity)
                .unwrap()
                .encode_component()
                .unwrap(),
            loaded().encode_component().unwrap()
        );
        assert_eq!(redo.matches_current(&caps, &world), Ok(true));
        redo.replay(&caps, &mut world).unwrap();
        assert_eq!(
            world.get::<Rack>(entity).unwrap().get_field(&slot).unwrap(),
            replacement
        );
    }
}

#[test]
fn indexed_undo_budget_includes_canonical_key_path_storage() {
    use super::contracts::{Rack, loaded};
    let id = ComponentTypeId::new(Rack::COMPONENT_ID);
    let index: ComponentFieldPath = "slots[0].damage".parse().unwrap();
    let key: ComponentFieldPath = r#"slots[key="A"].damage"#.parse().unwrap();
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Rack>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let mut world = World::new();
    let entity = world.spawn(loaded()).id();
    let mut tx = caps.begin_transaction(&mut world);
    tx.write_field(entity, &id, &key, 2u32.into()).unwrap();
    let fixed = tx.undo_retained_bytes() - key.retained_bytes();
    drop(tx);
    let raw_only = fixed + index.retained_bytes();
    let mut tx = caps
        .begin_transaction(&mut world)
        .with_undo_budget(raw_only);
    tx.write_field(entity, &id, &index, 2u32.into()).unwrap();
    assert!(!tx.undo_available());
    assert!(!tx.commit().unwrap().is_available());
    assert_eq!(caps.read_field(&world, entity, &id, &key), Ok(2u32.into()));
}
