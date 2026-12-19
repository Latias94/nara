use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentNumericDomain,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueKind, SchemaChangeKind, SchemaDiff,
};
use nara_scene_data::authoring::{
    AnimationTrackTarget, MigrationContext, MigrationDocumentSet, MigrationError, MigrationPlan,
    MigrationRegistry, PrefabInstance, RawRon, SceneComponent, SceneEntity, UnknownComponent,
};

use super::{asset, base, entity, layer};

fn health() -> ComponentTypeId {
    ComponentTypeId::new("probe.Health")
}

fn catalog(version: u32, name: &str, default: u64) -> ComponentSchemaCatalog {
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new(name),
        name,
        ComponentFieldPath::from_fields([name]),
        ComponentValueKind::U64,
    )
    .with_numeric_domain(ComponentNumericDomain::U16)
    .with_default_value(ComponentValue::U64(default));
    let schema = ComponentSchema::new(health(), "Health", ComponentSchemaVersion(version))
        .with_fields([field]);
    ComponentSchemaCatalog::from_components([schema]).unwrap()
}

const RAW: &str = "(hp: /* original */ 25)";

fn opaque() -> SceneComponent {
    SceneComponent::Unknown(UnknownComponent {
        type_id: health(),
        version: ComponentSchemaVersion::ONE,
        raw: RawRon::from_ron(RAW).unwrap(),
    })
}

fn sources() -> MigrationDocumentSet {
    let mut source = base();
    source.entities[0].components.insert(health(), opaque());
    let mut variant = layer(2, 1);
    variant
        .variant
        .as_mut()
        .unwrap()
        .overrides
        .insert("probe.Health.hp".into(), RawRon::from_ron("40").unwrap());
    MigrationDocumentSet {
        prefabs: [(asset(1), source), (asset(2), variant)].into(),
        animation_tracks: vec![AnimationTrackTarget {
            track_id: "damage".into(),
            component: health(),
            field_path: "hp".parse().unwrap(),
        }],
        ..Default::default()
    }
}

fn copy_value(
    _: &MigrationContext<'_>,
    value: &ComponentValue,
) -> Result<ComponentValue, MigrationError> {
    Ok(value.clone())
}

#[test]
fn same_version_drift_warns_and_materializes_the_original_default() {
    let old = catalog(1, "hp", 25);
    let new = catalog(1, "hp", 80);
    let mut docs = sources();
    let mut record = opaque();
    if let SceneComponent::Unknown(raw) = &mut record {
        raw.raw = RawRon::from_ron("()").unwrap();
    }
    docs.prefabs.get_mut(&asset(1)).unwrap().entities[0]
        .components
        .insert(health(), record);
    let registry = MigrationRegistry::new();
    let plan = MigrationPlan::preview(&docs, &old, &new, &registry);
    let diff = SchemaDiff::between(&old, &new);
    assert_eq!(plan.default_drift_warnings(), diff.changes());
    assert!(matches!(
        plan.default_drift_warnings(),
        [SchemaChangeKind::SameVersionDefaultDrift {
            old_default: Some(ComponentValue::U64(25)),
            new_default: Some(ComponentValue::U64(80)),
            postcard_hash_changed: true,
            ..
        }]
    ));
    plan.apply(&mut docs).unwrap();
    let value = docs.prefabs[&asset(1)].entities[0].components[&health()]
        .value()
        .unwrap();
    assert_eq!(value.get("hp"), Some(&ComponentValue::U64(25)));
    assert!(
        MigrationPlan::preview(&docs, &old, &new, &registry)
            .edits()
            .is_empty()
    );
}

#[test]
fn missing_ambiguous_cyclic_and_unmapped_plans_preserve_every_source() {
    let old = catalog(1, "hp", 25);
    let new = catalog(4, "life", 25);
    for case in ["missing", "ambiguous", "cycle", "unmapped", "invalid"] {
        let mut registry = MigrationRegistry::new();
        match case {
            "ambiguous" => {
                for (from, to) in [(1, 2), (2, 4), (1, 3), (3, 4)] {
                    registry.register(health(), from, to, copy_value);
                }
            }
            "cycle" => {
                registry.register(health(), 1, 2, copy_value);
                registry.register(health(), 2, 1, copy_value);
            }
            "unmapped" => {
                registry.register(health(), 1, 4, |_, value| {
                    Ok(ComponentValue::map([("life", value.field("hp")?.clone())]))
                });
            }
            "invalid" => {
                registry
                    .register(health(), 1, 4, |_, _| {
                        Ok(ComponentValue::map([("life", ComponentValue::U64(70_000))]))
                    })
                    .with_field_remap("hp".parse().unwrap(), "life".parse().unwrap());
            }
            _ => {}
        }
        let mut docs = sources();
        let plan = MigrationPlan::preview(&docs, &old, &new, &registry);
        assert!(
            plan.blocked_items().iter().any(|item| matches!(
                (case, &item.error),
                ("missing", MigrationError::MissingMigration { .. })
                    | ("ambiguous", MigrationError::AmbiguousPath { .. })
                    | ("cycle", MigrationError::CycleDetected { .. })
                    | ("unmapped", MigrationError::UnmappedField { .. })
                    | ("invalid", MigrationError::Codec(_))
            )),
            "{case}: {:?}",
            plan.blocked_items()
        );
        assert!(matches!(
            plan.apply(&mut docs),
            Err(MigrationError::Blocked(_))
        ));
        let SceneComponent::Unknown(raw) =
            &docs.prefabs[&asset(1)].entities[0].components[&health()]
        else {
            panic!("lost opaque record");
        };
        assert_eq!(raw.raw.as_ron().as_bytes(), RAW.as_bytes());
        assert_eq!(docs, sources());
    }
}

#[test]
fn multihop_transforms_cover_child_overrides_and_added_components_once() {
    let old = catalog(1, "hp", 25);
    let new = catalog(3, "hp", 25);
    let mut registry = MigrationRegistry::new();
    registry
        .register(health(), 1, 2, copy_value)
        .with_field_remap("hp".parse().unwrap(), "life".parse().unwrap());
    registry
        .register(health(), 2, 3, copy_value)
        .with_field_transform(
            "life".parse().unwrap(),
            "hp".parse().unwrap(),
            |ctx, value| {
                assert_eq!(ctx.from_version, 2);
                Ok(ComponentValue::U64(value.as_u64().unwrap() + 1))
            },
        );
    let mut docs = sources();
    let key = format!("child:{}/probe.Health.hp", entity(5));
    let mut instance = PrefabInstance::new(asset(3));
    instance.added_components.insert(health(), opaque());
    instance
        .overrides
        .insert(key.clone(), RawRon::from_ron("50").unwrap());
    let mut child = SceneEntity::new(entity(4), "Mount");
    child.parent = Some(entity(1));
    child.prefab = Some(instance);
    docs.prefabs
        .get_mut(&asset(2))
        .unwrap()
        .variant
        .as_mut()
        .unwrap()
        .added_children
        .push(child);
    let plan = MigrationPlan::preview(&docs, &old, &new, &registry);
    let mut stale = docs.clone();
    stale.animation_tracks.clear();
    assert!(matches!(
        plan.apply(&mut stale),
        Err(MigrationError::StalePlan)
    ));
    plan.apply(&mut docs).unwrap();
    let layer = docs.prefabs[&asset(2)].variant.as_ref().unwrap();
    assert_eq!(layer.overrides["probe.Health.hp"].as_ron(), "41");
    let mount = layer.added_children[0].prefab.as_ref().unwrap();
    assert_eq!(mount.added_components[&health()].version().get(), 3);
    assert_eq!(mount.overrides[&key].as_ron(), "51");
    let again = MigrationPlan::preview(&docs, &old, &new, &registry);
    assert!(again.blocked_items().is_empty());
    assert!(again.edits().is_empty());
}

#[test]
fn colliding_destination_keys_never_replace_an_existing_override() {
    let old = catalog(1, "hp", 25);
    let new = catalog(2, "life", 25);
    let mut registry = MigrationRegistry::new();
    registry
        .register(health(), 1, 2, |_, value| {
            Ok(ComponentValue::map([("life", value.field("hp")?.clone())]))
        })
        .with_field_remap("hp".parse().unwrap(), "life".parse().unwrap());
    let mut docs = sources();
    docs.prefabs
        .get_mut(&asset(2))
        .unwrap()
        .variant
        .as_mut()
        .unwrap()
        .overrides
        .insert("probe.Health::life".into(), RawRon::from_ron("55").unwrap());
    let plan = MigrationPlan::preview(&docs, &old, &new, &registry);
    assert!(
        plan.blocked_items()
            .iter()
            .any(|item| matches!(item.error, MigrationError::OverrideCollision(_)))
    );
    assert!(plan.apply(&mut docs).is_err());
    assert_eq!(
        docs.prefabs[&asset(2)]
            .variant
            .as_ref()
            .unwrap()
            .overrides
            .len(),
        2
    );
}
