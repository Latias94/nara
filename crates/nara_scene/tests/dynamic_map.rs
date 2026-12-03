#![cfg(feature = "authoring")]

use std::collections::BTreeMap;

use bevy_ecs::component::Component;
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentValue, Schema};
use nara_scene::authoring::{
    PrefabInstance, RawRon, SceneDocument, SceneEntity,
    prefab::{PrefabOverridePath, decode_override_value, encode_override_value, expand_prefabs},
};
use uuid::Uuid;

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(id = "game.ScriptParameters", version = 1)]
struct ScriptParameters {
    params: BTreeMap<String, ComponentValue>,
}

fn entity(number: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn asset(number: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn child(instance: EntityUuid, local: EntityUuid) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::new_v5(
        &instance.as_uuid(),
        local.as_uuid().as_bytes(),
    ))
    .unwrap()
}

fn document(number: u128, entities: Vec<SceneEntity>) -> SceneDocument {
    SceneDocument {
        id: DocumentId::try_from_uuid(Uuid::from_u128(number)).unwrap(),
        assets: BTreeMap::new(),
        entities,
        animation_targets: Default::default(),
    }
}

fn catalog() -> ComponentSchemaCatalog {
    ComponentSchemaCatalog::from_components([ScriptParameters::type_schema().unwrap()]).unwrap()
}

fn parameters(target: EntityUuid, nested_target: EntityUuid) -> ScriptParameters {
    use ComponentValue as Value;
    ScriptParameters {
        params: BTreeMap::from([
            ("asset".into(), Value::AssetReference(asset(500))),
            ("target".into(), Value::EntityReference(target)),
            ("damage".into(), Value::f64(7.25).unwrap()),
            ("enabled".into(), Value::Bool(true)),
            ("plain_uuid".into(), Value::String(entity(11).to_string())),
            (
                "asset_like_text".into(),
                Value::String(asset(999).to_string()),
            ),
            (
                "nested".into(),
                Value::List(vec![Value::map([
                    ("target", Value::EntityReference(nested_target)),
                    ("external", Value::EntityReference(entity(42))),
                    ("asset", Value::AssetReference(asset(501))),
                    ("signed", Value::I64(-2)),
                    ("unsigned", Value::U64(u64::MAX)),
                    ("samples", Value::PackedF32(vec![-1.5, 0.5])),
                    ("empty", Value::Null),
                ])]),
            ),
        ]),
    }
}

fn prefab() -> SceneDocument {
    let mut root = SceneEntity::new(entity(10), "Prefab root");
    root.set(&parameters(entity(11), entity(12))).unwrap();
    let mut near = SceneEntity::new(entity(11), "Near target");
    let mut far = SceneEntity::new(entity(12), "Far target");
    near.parent = Some(root.id);
    far.parent = Some(root.id);
    document(100, vec![root, near, far])
}

fn mount(id: EntityUuid) -> SceneEntity {
    let mut mount = SceneEntity::new(id, "Script prefab instance");
    mount.prefab = Some(PrefabInstance::new(asset(200)));
    mount
}

fn params(document: &SceneDocument, id: EntityUuid) -> ScriptParameters {
    document
        .entities
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .typed()
        .unwrap()
        .unwrap()
}

#[cfg(any(unix, windows))]
#[test]
fn compact_prefab_and_scene_round_trip_mixed_values_and_remap_internal_uuids() {
    let schemas = catalog();
    let ron = prefab()
        .to_ron_for_path(
            std::path::Path::new("script.prefab.ron"),
            schemas.components(),
        )
        .unwrap();
    assert!(ron.starts_with("Prefab("));
    assert!(ron.contains(r#"type:"asset_ref""#));
    assert!(ron.contains(r#"type:"entity_ref""#));
    let prefab = SceneDocument::parse_with(&ron, schemas.components()).unwrap();
    assert_eq!(
        params(&prefab, entity(10)),
        parameters(entity(11), entity(12))
    );

    let id = entity(1);
    let source = document(
        300,
        vec![mount(id), SceneEntity::new(entity(42), "External")],
    );
    let expanded = expand_prefabs(&source, &schemas, |_| Ok::<_, &str>(prefab.clone())).unwrap();
    let expected = parameters(child(id, entity(11)), child(id, entity(12)));
    assert_eq!(params(&expanded.document, id), expected);
    let ron = expanded
        .document
        .to_ron_for_path(
            std::path::Path::new("script.scene.ron"),
            schemas.components(),
        )
        .unwrap();
    assert!(ron.starts_with("Scene("));
    let scene = SceneDocument::parse_with(&ron, schemas.components()).unwrap();
    assert_eq!(params(&scene, id), expected);
}

#[test]
fn compact_scene_round_trips_dynamic_maps_at_the_value_depth_limit() {
    let schemas = catalog();
    let lists = (0..39).fold(ComponentValue::Null, |item, _| {
        ComponentValue::List(vec![item])
    });
    let maps = (0..39).fold(ComponentValue::Null, |item, _| {
        ComponentValue::map([("type", item)])
    });
    let expected = ScriptParameters {
        params: BTreeMap::from([("lists".into(), lists), ("maps".into(), maps)]),
    };
    let mut row = SceneEntity::new(entity(1), "Nested parameters");
    row.set(&expected).unwrap();
    let source = document(300, vec![row]);
    let ron = source.to_ron_with(schemas.components()).unwrap();
    let scene = SceneDocument::parse_with(&ron, schemas.components()).unwrap();
    assert_eq!(params(&scene, entity(1)), expected);
}

#[test]
fn compact_dynamic_decode_stops_at_the_list_and_packed_budgets() {
    let schemas = catalog();
    let path = PrefabOverridePath::parse("game.ScriptParameters.params", &schemas).unwrap();
    let assets = BTreeMap::new();
    for (value, limit) in [
        (
            format!(
                r#"{{"items":[{}false]}}"#,
                "Some((type:\"null\")),".repeat(16_383)
            ),
            "NodeLimit",
        ),
        (
            format!(
                r#"{{"items":Some((type:"packed_u32",value:[{}false]))}}"#,
                "0,".repeat(1_048_576)
            ),
            "ByteLimit",
        ),
    ] {
        let raw = RawRon::from_ron(&value).unwrap();
        let error = decode_override_value(&path, &raw, &schemas, &assets).unwrap_err();
        assert!(error.to_string().contains(limit), "{error}");

        let text = format!(
            r#"Scene(version:1,id:"{}",entities:[(id:"{}",name:"Parameters",components:{{"game.ScriptParameters":(params:{})}})])"#,
            document(300, Vec::new()).id,
            entity(1),
            raw.as_ron(),
        );
        let error = SceneDocument::parse_with(&text, schemas.components()).unwrap_err();
        assert!(error.to_string().contains(limit), "{error}");
    }
}

#[test]
fn prefab_dynamic_entry_overrides_use_the_fields_remaining_depth() {
    let schemas = catalog();
    let path = PrefabOverridePath::parse("game.ScriptParameters.params.target", &schemas).unwrap();
    let assets = BTreeMap::new();
    let nested = |count| {
        (0..count).fold(ComponentValue::Null, |value, _| {
            ComponentValue::List(vec![value])
        })
    };
    let allowed = encode_override_value(&path, &nested(39), &schemas, &assets).unwrap();
    assert_eq!(
        decode_override_value(&path, &allowed, &schemas, &assets).unwrap(),
        nested(39)
    );

    let error = encode_override_value(&path, &nested(40), &schemas, &assets).unwrap_err();
    assert!(error.to_string().contains("DepthLimit"), "{error}");
    let raw = RawRon::from_ron(&format!("[{}]", allowed.as_ron())).unwrap();
    let error = decode_override_value(&path, &raw, &schemas, &assets).unwrap_err();
    assert!(error.to_string().contains("DepthLimit"), "{error}");
}

#[cfg(feature = "cook")]
#[test]
fn native_postcard_and_scene_cook_agree_at_nested_dynamic_map_depth_limit() {
    use nara_scene::cook::cook_scene;

    #[derive(Component, Schema, Debug, PartialEq)]
    #[schema(id = "game.ParameterSets", version = 1)]
    struct ParameterSets {
        sets: Vec<BTreeMap<String, ComponentValue>>,
    }

    let schema = ParameterSets::type_schema().unwrap();
    let schemas = ComponentSchemaCatalog::from_components([schema.clone()]).unwrap();
    for (depth, accepted) in [(38, true), (39, false)] {
        let value = (0..depth).fold(ComponentValue::Null, |item, _| {
            ComponentValue::List(vec![item])
        });
        let sets = BTreeMap::from([("nested".to_owned(), value)]);
        let native = ParameterSets {
            sets: vec![sets.clone()],
        };
        let authored = ComponentValue::map([(
            "sets",
            ComponentValue::List(vec![ComponentValue::Map(sets.clone())]),
        )]);
        let mut row = SceneEntity::new(entity(1), "Parameter sets");
        row.components.insert(
            schema.id().clone(),
            nara_scene::authoring::SceneComponent::known(schema.version(), authored.clone()),
        );
        let source = document(300, vec![row]);
        let (native_bytes, catalog_bytes) = (
            native.encode_postcard(),
            schema.encode_postcard_value(&authored),
        );
        assert_eq!(native_bytes.is_ok(), accepted);
        assert_eq!(catalog_bytes.is_ok(), accepted);
        assert_eq!(
            cook_scene(&source, &schemas, |_| Err::<SceneDocument, _>("no prefab")).is_ok(),
            accepted
        );

        let open_wire =
            nara_reflect::runtime_wire::encode_postcard(&vec![ComponentValue::Map(sets)]).unwrap();
        let decoded = ParameterSets::decode_postcard(&open_wire);
        if accepted {
            assert_eq!(native_bytes.unwrap(), catalog_bytes.unwrap());
            assert_eq!(decoded.unwrap(), native);
        } else {
            assert!(decoded.is_err());
        }
    }
}

#[cfg(feature = "cook")]
#[test]
fn sparse_prefab_dynamic_defaults_remap_and_support_overrides_before_and_after_ron() {
    use bevy_ecs::world::World;
    use nara_scene::{
        authoring::SceneComponent,
        cook::cook_scene,
        cooked::{CookedRegistry, CookedScene},
    };

    #[derive(Component, Schema)]
    #[schema(id = "game.DefaultParameters", version = 1)]
    struct DefaultParameters {
        #[schema(default = BTreeMap::from([
            ("target".to_owned(), ComponentValue::EntityReference(entity(11))),
            ("damage".to_owned(), ComponentValue::U64(1)),
        ]))]
        params: BTreeMap<String, ComponentValue>,
    }

    let schema = DefaultParameters::type_schema().unwrap();
    let schemas = ComponentSchemaCatalog::from_components([schema.clone()]).unwrap();
    let mut root = SceneEntity::new(entity(10), "Root");
    root.components.insert(
        schema.id().clone(),
        SceneComponent::known(schema.version(), ComponentValue::Map(BTreeMap::new())),
    );
    let mut target = SceneEntity::new(entity(11), "Target");
    target.parent = Some(root.id);
    let sparse = document(100, vec![root, target]);
    let ron = sparse.to_ron_with(schemas.components()).unwrap();
    let reloaded = SceneDocument::parse_with(&ron, schemas.components()).unwrap();

    let mut instance = mount(entity(1));
    instance.prefab.as_mut().unwrap().overrides.insert(
        "game.DefaultParameters.params.damage".into(),
        RawRon::from_ron(r#"Some((type:"u64",value:5))"#).unwrap(),
    );
    let source = document(300, vec![instance]);
    let cook = |prefab: &SceneDocument| {
        cook_scene(&source, &schemas, |_| Ok::<_, &str>(prefab.clone())).unwrap()
    };
    let output = cook(&sparse);
    assert_eq!(output.bytes, cook(&reloaded).bytes);
    let cooked = CookedScene::parse(&output.bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<DefaultParameters>()
        .unwrap();
    let mut world = World::new();
    let spawned = cooked.instantiate(&mut world, &registry).unwrap();
    assert_eq!(
        world
            .get::<DefaultParameters>(spawned[&entity(1)])
            .unwrap()
            .params,
        BTreeMap::from([
            (
                "target".into(),
                ComponentValue::EntityReference(child(entity(1), entity(11)))
            ),
            ("damage".into(), ComponentValue::U64(5)),
        ])
    );
}

#[test]
fn prefab_overrides_replace_individual_entries_and_the_whole_dynamic_map() {
    use ComponentValue as Value;

    let schemas = catalog();
    let prefab = prefab();
    let mut single = mount(entity(1));
    let mut whole = mount(entity(2));
    let replace = |mount: &mut SceneEntity, field: &str, value: Value| {
        let path = PrefabOverridePath::parse(
            &format!("{}.{field}", ScriptParameters::COMPONENT_ID),
            &schemas,
        )
        .unwrap();
        let raw = encode_override_value(&path, &value, &schemas, &BTreeMap::new()).unwrap();
        mount
            .prefab
            .as_mut()
            .unwrap()
            .overrides
            .insert(path.canonical_key(&schemas), raw);
    };
    replace(&mut single, "params.damage", Value::f64(2.75).unwrap());
    replace(
        &mut single,
        "params.target",
        Value::EntityReference(entity(12)),
    );
    replace(
        &mut single,
        "params.nested[0].asset",
        Value::AssetReference(asset(502)),
    );
    replace(
        &mut whole,
        "params",
        Value::map([
            ("asset", Value::AssetReference(asset(503))),
            (
                "targets",
                Value::List(vec![
                    Value::EntityReference(entity(11)),
                    Value::EntityReference(entity(42)),
                ]),
            ),
        ]),
    );
    let source = document(
        300,
        vec![single, whole, SceneEntity::new(entity(42), "External")],
    );
    let ron = source.to_ron_with(schemas.components()).unwrap();
    let source = SceneDocument::parse_with(&ron, schemas.components()).unwrap();
    let expanded = expand_prefabs(&source, &schemas, |_| Ok::<_, &str>(prefab.clone())).unwrap();

    let single = params(&expanded.document, entity(1));
    let first_target = child(entity(1), entity(12));
    let mut expected = parameters(first_target, first_target);
    expected
        .params
        .insert("damage".into(), Value::f64(2.75).unwrap());
    expected
        .set_field(
            &"params.nested[0].asset".parse().unwrap(),
            Value::AssetReference(asset(502)),
        )
        .unwrap();
    assert_eq!(single, expected);

    let whole = params(&expanded.document, entity(2));
    assert_eq!(
        whole.params,
        BTreeMap::from([
            ("asset".into(), Value::AssetReference(asset(503))),
            (
                "targets".into(),
                Value::List(vec![
                    Value::EntityReference(child(entity(2), entity(11))),
                    Value::EntityReference(entity(42))
                ])
            ),
        ])
    );
}

#[cfg(feature = "cook")]
#[test]
fn cook_records_dynamic_asset_dependencies_and_checks_references_on_nscn_load() {
    use bevy_ecs::world::World;
    use nara_asset::AssetProductRef;
    use nara_scene::{
        cook::cook_scene,
        cooked::{CookedRegistry, CookedScene, CookedSceneError},
    };

    let id = entity(1);
    let source = document(
        300,
        vec![mount(id), SceneEntity::new(entity(42), "External")],
    );
    let prefab = prefab();
    let output = cook_scene(&source, &catalog(), |_| Ok::<_, &str>(prefab.clone())).unwrap();
    let expected = [500, 501].map(|number| AssetProductRef::primary(asset(number)));
    assert_eq!(output.prefab_dependencies, [asset(200)]);
    assert_eq!(output.asset_dependencies, expected);
    let cooked = CookedScene::parse(&output.bytes).unwrap();
    assert_eq!(cooked.asset_dependencies(), expected);

    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<ScriptParameters>()
        .unwrap();
    let mut world = World::new();
    let spawned = cooked.instantiate(&mut world, &registry).unwrap();
    assert_eq!(
        world.get(spawned[&id]),
        Some(&parameters(child(id, entity(11)), child(id, entity(12))))
    );

    // Replace the nested asset's dependency entry while keeping its typed component payload.
    let mut changed = output.bytes;
    changed[68..100].copy_from_slice(&AssetProductRef::primary(asset(502)).to_bytes());
    let missing = CookedScene::parse(&changed).unwrap();
    let before = world.entity_count();
    assert!(matches!(missing.instantiate(&mut world, &registry),
        Err(CookedSceneError::MissingAssetReference { asset, .. }) if asset == expected[1]));
    assert_eq!(world.entity_count(), before);
}

#[cfg(feature = "cook")]
#[test]
fn cook_rejects_missing_entities_inside_dynamic_maps() {
    use nara_scene::cook::{CookSceneError, cook_scene};

    let source = document(300, vec![mount(entity(1))]);
    let prefab = prefab();
    assert!(
        matches!(cook_scene(&source, &catalog(), |_| Ok::<_, &str>(prefab.clone())),
        Err(CookSceneError::MissingEntityReference { target, .. }) if target == entity(42))
    );
}
