use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind,
};
use nara_scene_data::{
    PrefabConflictReason, PrefabOverrideOutcome, PrefabThreeWayConflict,
    authoring::{
        PrefabInstance, PrefabOverride, RawRon, SceneComponent, SceneDocument, SceneEntity,
    },
    reconcile_prefab_overrides,
};

use super::{asset, base, entity};

fn health() -> ComponentTypeId {
    ComponentTypeId::new("probe.Health")
}

fn snapshot(hp: u64) -> SceneDocument {
    let mut doc = base();
    for id in [3, 2] {
        let mut child = SceneEntity::new(entity(id), "Child");
        child.parent = Some(entity(1));
        child.components.insert(
            health(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("hp", ComponentValue::U64(hp))]),
            ),
        );
        doc.entities.push(child);
    }
    doc
}

fn edit(id: u128) -> PrefabOverride {
    PrefabOverride {
        entity: entity(id),
        component: health(),
        path: Some(ComponentFieldPath::from_fields(["hp"])),
        value: ComponentValue::U64(40),
    }
}

#[test]
fn local_override_follows_its_uuid_across_reparenting_and_reordering() {
    let old = snapshot(25);
    let mut new = old.clone();
    new.entities[1].parent = Some(entity(2));
    new.entities.reverse();
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new("hp"),
        "hp",
        ComponentFieldPath::from_fields(["hp"]),
        ComponentValueKind::U64,
    );
    let schema =
        ComponentSchema::new(health(), "Health", ComponentSchemaVersion::ONE).with_fields([field]);
    let schemas = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let mut instance = PrefabInstance::new(asset(1));
    instance.overrides.insert(
        format!("child:{}/probe.Health::hp", entity(3)),
        RawRon::from_ron("40").unwrap(),
    );
    let edits =
        PrefabOverride::decode_all(&old, &instance.overrides, &schemas, &old.assets).unwrap();
    assert_eq!(edits, [edit(3)]);
    let report = reconcile_prefab_overrides(&old, &new, &edits);
    assert_eq!(report.preserved().count(), 1);
    assert_eq!(
        report.relocated().next(),
        Some(&PrefabOverrideOutcome::Preserved {
            entity: entity(3),
            component: health(),
            path: edit(3).path,
            relocated_parent: Some((Some(entity(1)), Some(entity(2)))),
        })
    );
    assert!(!report.has_conflicts());
}

#[test]
fn unrelated_edits_preserve_fields_and_matching_replacements_are_redundant() {
    let old = snapshot(25);
    let mut new = snapshot(40);
    new.entities[1].components.insert(
        health(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([
                ("hp", ComponentValue::U64(25)),
                ("shield", ComponentValue::Bool(true)),
            ]),
        ),
    );
    let report = reconcile_prefab_overrides(&old, &new, &[edit(3), edit(2)]);
    assert_eq!(
        report,
        reconcile_prefab_overrides(&old, &new, &[edit(2), edit(3)])
    );
    assert_eq!(report.redundant().count(), 1);
    assert_eq!(report.relocated().count(), 0);
    assert_eq!(
        report.outcomes,
        [
            PrefabOverrideOutcome::RedundantWithNewBase {
                entity: entity(2),
                component: health(),
                path: edit(2).path
            },
            PrefabOverrideOutcome::Preserved {
                entity: entity(3),
                component: health(),
                path: edit(3).path,
                relocated_parent: None
            },
        ]
    );
}

#[test]
fn divergent_edits_retain_all_three_values() {
    let report = reconcile_prefab_overrides(&snapshot(25), &snapshot(30), &[edit(2)]);
    assert!(report.has_conflicts());
    assert_eq!(
        report.conflicts().next(),
        Some(&PrefabThreeWayConflict {
            entity: entity(2),
            component: health(),
            path: edit(2).path,
            old_base: Some(ComponentValue::U64(25)),
            new_base: Some(ComponentValue::U64(30)),
            override_value: Some(ComponentValue::U64(40)),
            reason: PrefabConflictReason::BaseAndOverrideBothModified,
        })
    );
    assert!(report.to_string().contains("probe.Health::hp"));
}

#[test]
fn removed_targets_and_changed_shapes_retain_the_override() {
    use PrefabConflictReason::*;
    let old = snapshot(25);
    for reason in [
        EntityRemovedInBase,
        ComponentRemovedInBase,
        FieldRemovedInBase,
        IncompatibleValueShape,
    ] {
        let mut new = old.clone();
        let target = &mut new.entities[1];
        match reason {
            EntityRemovedInBase => {
                new.entities.remove(1);
            }
            ComponentRemovedInBase => target.components.clear(),
            FieldRemovedInBase | IncompatibleValueShape => {
                let name = if reason == FieldRemovedInBase {
                    "other"
                } else {
                    "hp"
                };
                target.components.insert(
                    health(),
                    SceneComponent::known(
                        ComponentSchemaVersion::ONE,
                        ComponentValue::map([(name, ComponentValue::Bool(true))]),
                    ),
                );
            }
            BaseAndOverrideBothModified => unreachable!(),
        }
        let report = reconcile_prefab_overrides(&old, &new, &[edit(3)]);
        assert_eq!(report.outcomes.len(), 1);
        let conflict = report.conflicts().next().unwrap();
        assert_eq!(conflict.reason, reason);
        assert_eq!(conflict.old_base, Some(ComponentValue::U64(25)));
        assert_eq!(
            conflict.new_base,
            (reason == IncompatibleValueShape).then_some(ComponentValue::Bool(true))
        );
        assert_eq!(conflict.override_value, Some(ComponentValue::U64(40)));
    }
}
