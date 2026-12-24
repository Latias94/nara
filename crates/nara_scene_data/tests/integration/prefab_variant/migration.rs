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

fn float_catalog(version: u32) -> ComponentSchemaCatalog {
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new("hp"),
        "hp",
        ComponentFieldPath::from_fields(["hp"]),
        ComponentValueKind::F64,
    );
    let schema = ComponentSchema::new(health(), "Health", ComponentSchemaVersion(version))
        .with_fields([field]);
    ComponentSchemaCatalog::from_components([schema]).unwrap()
}

#[test]
fn signed_zero_edit_invalidates_a_migration_preview() {
    let catalog = float_catalog(1);
    let mut docs = MigrationDocumentSet {
        documents: vec![base()],
        ..Default::default()
    };
    let record = |zero| {
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("hp", ComponentValue::f64(zero).unwrap())]),
        )
    };
    docs.documents[0].entities[0]
        .components
        .insert(health(), record(0.0));
    let plan = MigrationPlan::preview(&docs, &catalog, &catalog, &MigrationRegistry::new());
    docs.documents[0].entities[0]
        .components
        .insert(health(), record(-0.0));
    assert!(matches!(
        plan.apply(&mut docs),
        Err(MigrationError::StalePlan)
    ));
}

#[test]
fn override_transform_keeps_the_sign_of_zero() {
    let mut docs = sources();
    docs.prefabs.remove(&asset(1));
    docs.prefabs
        .get_mut(&asset(2))
        .unwrap()
        .variant
        .as_mut()
        .unwrap()
        .overrides
        .insert("probe.Health.hp".into(), RawRon::from_ron("0.0").unwrap());
    let mut registry = MigrationRegistry::new();
    registry
        .register(health(), 1, 2, copy_value)
        .with_field_transform("hp".parse().unwrap(), "hp".parse().unwrap(), |_, _| {
            Ok(ComponentValue::f64(-0.0).unwrap())
        });
    let plan = MigrationPlan::preview(&docs, &float_catalog(1), &float_catalog(2), &registry);
    plan.apply(&mut docs).unwrap();
    let layer = docs.prefabs[&asset(2)].variant.as_ref().unwrap();
    let value = layer.overrides["probe.Health.hp"].as_ron();
    assert_eq!(
        value.parse::<f64>().unwrap().to_bits(),
        (-0.0_f64).to_bits()
    );
}

#[test]
fn unchanged_paths_still_advance_past_the_migration_step() {
    let mut docs = sources();
    docs.prefabs.remove(&asset(1));
    let old = catalog(1, "hp", 25);
    let new = catalog(2, "hp", 25);
    let mut registry = MigrationRegistry::new();
    registry.register(health(), 1, 2, copy_value);
    for track_only in [false, true] {
        let mut input = docs.clone();
        if track_only {
            input.prefabs.clear();
        } else {
            input.animation_tracks.clear();
        }
        let plan = MigrationPlan::preview(&input, &old, &new, &registry);
        plan.apply(&mut input).unwrap();
        assert_eq!(input.path_versions[&health()], 2);
        let again = MigrationPlan::preview(&input, &old, &new, &MigrationRegistry::new());
        assert!(again.blocked_items().is_empty());
    }
}

#[test]
fn removing_a_default_materializes_sparse_known_values_before_validation() {
    let old = catalog(1, "hp", 25);
    let mut schema = old.components()[0].clone();
    schema.fields[0].default_value = None;
    let new = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let mut source = base();
    source.entities[0].components.insert(
        health(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::Map(Default::default()),
        ),
    );
    let mut docs = MigrationDocumentSet {
        documents: vec![source],
        ..Default::default()
    };
    let plan = MigrationPlan::preview(&docs, &old, &new, &MigrationRegistry::new());
    plan.apply(&mut docs).unwrap();
    let value = docs.documents[0].entities[0].components[&health()]
        .value()
        .unwrap();
    assert_eq!(value.get("hp"), Some(&ComponentValue::U64(25)));
}

#[test]
fn variant_added_instance_can_use_inherited_asset_aliases() {
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new("icon"),
        "icon",
        ComponentFieldPath::from_fields(["icon"]),
        ComponentValueKind::AssetRef,
    )
    .with_capability(nara_reflect::ComponentCapability::AssetRef);
    let schema =
        ComponentSchema::new(health(), "Health", ComponentSchemaVersion::ONE).with_fields([field]);
    let catalog = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let mut parent = base();
    parent.assets.insert(
        "icon".into(),
        nara_scene_data::authoring::SceneAssetRecord {
            id: asset(4),
            hint: nara_core::vfs::VfsPath::new("icon.png").unwrap(),
        },
    );
    let mut nested = PrefabInstance::new(asset(3));
    nested.overrides.insert(
        "probe.Health.icon".into(),
        RawRon::from_ron(r#""@icon""#).unwrap(),
    );
    let mut child = SceneEntity::new(entity(5), "Mount");
    child.parent = Some(entity(1));
    child.prefab = Some(nested);
    let mut variant = layer(2, 1);
    variant.variant.as_mut().unwrap().added_children.push(child);
    let docs = MigrationDocumentSet {
        prefabs: [(asset(1), parent), (asset(2), variant)].into(),
        ..Default::default()
    };
    let plan = MigrationPlan::preview(&docs, &catalog, &catalog, &MigrationRegistry::new());
    assert!(
        plan.blocked_items().is_empty(),
        "{:?}",
        plan.blocked_items()
    );
}

#[test]
fn explicit_and_implicit_variant_root_overrides_collide() {
    let mut docs = sources();
    let catalog = catalog(1, "hp", 25);
    docs.prefabs
        .get_mut(&asset(2))
        .unwrap()
        .variant
        .as_mut()
        .unwrap()
        .overrides
        .insert(
            format!("child:{}/probe.Health.hp", entity(1)),
            RawRon::from_ron("55").unwrap(),
        );
    let plan = MigrationPlan::preview(&docs, &catalog, &catalog, &MigrationRegistry::new());
    assert!(
        plan.blocked_items()
            .iter()
            .any(|item| matches!(item.error, MigrationError::OverrideCollision(_)))
    );
}
