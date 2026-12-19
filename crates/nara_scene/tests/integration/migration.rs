use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema, SchemaValue};
use nara_scene::{
    authoring::{
        AnimationTrackTarget, MigrationDocumentSet, MigrationPlan, MigrationRegistry,
        PrefabInstance, RawRon, SceneComponent, SceneDocument, SceneEntity,
        prefab::{PrefabVariant, expand_prefabs},
    },
    cook::cook_flattened_scene,
};
use uuid::Uuid;

#[derive(Schema)]
#[schema(id = "probe.Health", version = 1)]
struct HealthV1 {
    #[schema(default = 25)]
    hp: u16,
}

#[derive(SchemaValue)]
struct HealthStats {
    max_hp: u16,
}

#[derive(Schema)]
#[schema(id = "probe.Health", version = 2)]
struct HealthV2 {
    #[schema(default = HealthStats { max_hp: 25 })]
    stats: HealthStats,
}

fn document(id: u128) -> SceneDocument {
    SceneDocument::new(DocumentId::try_from_uuid(Uuid::from_u128(id)).unwrap())
}

fn entity(id: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(id)).unwrap()
}

#[test]
fn migrate_elided_prefab_default_sparse_layers_and_track_then_cook() {
    let old = ComponentSchemaCatalog::from_components([HealthV1::type_schema().unwrap()]).unwrap();
    let new = ComponentSchemaCatalog::from_components([HealthV2::type_schema().unwrap()]).unwrap();
    let health = ComponentTypeId::new(HealthV1::COMPONENT_ID);
    let base_id = AssetId::try_from_uuid(Uuid::from_u128(11)).unwrap();
    let variant_id = AssetId::try_from_uuid(Uuid::from_u128(12)).unwrap();
    let mut base = document(1);
    let mut root = SceneEntity::new(entity(10), "Health");
    root.set(&HealthV1 { hp: 25 }).unwrap();
    base.entities.push(root);
    let source = base.to_ron_with(old.components()).unwrap();
    let base = SceneDocument::parse_with(&source, new.components()).unwrap();
    assert!(matches!(
        base.entities[0].components[&health],
        SceneComponent::Unknown(_)
    ));

    let mut variant = document(2);
    let mut layer = PrefabVariant::new(base_id);
    layer
        .overrides
        .insert("probe.Health.hp".into(), RawRon::from_ron("40").unwrap());
    variant.variant = Some(layer);
    let mut scene = document(3);
    for (index, asset) in [(21, base_id), (22, variant_id), (23, variant_id)] {
        let mut instance = PrefabInstance::new(asset);
        if index == 23 {
            instance
                .overrides
                .insert("probe.Health::hp".into(), RawRon::from_ron("50").unwrap());
        }
        let mut row = SceneEntity::new(entity(index), "Instance");
        row.prefab = Some(instance);
        scene.entities.push(row);
    }
    let mut documents = MigrationDocumentSet {
        documents: vec![scene],
        prefabs: [(base_id, base), (variant_id, variant)].into(),
        animation_tracks: vec![AnimationTrackTarget {
            track_id: "damage".into(),
            component: health.clone(),
            field_path: "hp".parse().unwrap(),
        }],
        ..Default::default()
    };
    let mut registry = MigrationRegistry::new();
    registry
        .register(health, 1, 2, |context, value| {
            assert_eq!((context.from_version, context.to_version), (1, 2));
            let stats = ComponentValue::map([("max_hp", value.field("hp")?.clone())]);
            Ok(ComponentValue::map([("stats", stats)]))
        })
        .with_field_remap("hp".parse().unwrap(), "stats.max_hp".parse().unwrap());

    let plan = MigrationPlan::preview(&documents, &old, &new, &registry);
    assert!(
        plan.blocked_items().is_empty(),
        "{:?}",
        plan.blocked_items()
    );
    assert_eq!(plan.edits().len(), 4);
    assert_eq!(plan.apply(&mut documents).unwrap().edits_applied, 4);
    assert_eq!(plan.apply(&mut documents).unwrap().edits_applied, 0);
    let second = MigrationPlan::preview(&documents, &old, &new, &registry);
    assert!(second.edits().is_empty());
    assert!(second.blocked_items().is_empty());
    assert_eq!(
        documents.animation_tracks[0].field_path.to_string(),
        "stats.max_hp"
    );

    let key = "probe.Health.stats.max_hp";
    let layer = documents.prefabs[&variant_id].variant.as_ref().unwrap();
    assert_eq!(layer.overrides[key].as_ron(), "40");
    let instance = documents.documents[0].entities[2].prefab.as_ref().unwrap();
    assert_eq!(instance.overrides[key].as_ron(), "50");

    let reload = |doc: &SceneDocument| {
        SceneDocument::parse_with(
            &doc.to_ron_with(new.components()).unwrap(),
            new.components(),
        )
    };
    let scene = reload(&documents.documents[0]).unwrap();
    let expanded = expand_prefabs(&scene, &new, |id| reload(&documents.prefabs[&id])).unwrap();
    for (id, expected) in [(21, 25), (22, 40), (23, 50)] {
        let row = expanded.resolve_target(entity(id), &[]).unwrap();
        assert_eq!(
            row.typed::<HealthV2>().unwrap().unwrap().stats.max_hp,
            expected
        );
    }
    let cooked = cook_flattened_scene(&expanded.document, &new).unwrap();
    assert!(!cooked.bytes.is_empty());
}
