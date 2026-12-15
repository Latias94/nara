use std::collections::BTreeMap;

use nara_ecs::Component;
use nara_reflect::{
    AssetReferenceDemand, ComponentCapability, ComponentRegistryError, ComponentSchemaCatalog,
    ComponentShapeErrorKind, ComponentValue, ComponentValueKind, ComponentValueShape, Schema,
};

fn nested_lists(count: usize) -> ComponentValue {
    (0..count).fold(ComponentValue::Null, |item, _| {
        ComponentValue::List(vec![item])
    })
}

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(id = "game.ScriptParams", version = 1, attr("editor.group" = "Combat", "editor.order" = -4))]
#[schema(attr("script.export" = true))]
struct ScriptParams {
    #[schema(default, attr("editor.widget" = "curve", "editor.step" = 0.25))]
    #[schema(attr("script.export" = false, "vendor.mask" = 0xffff_ffff_ffff_ffff_u64))]
    params: BTreeMap<String, ComponentValue>,
}

#[test]
fn prepared_writes_preserve_signed_zero_in_scalars_and_nested_packed_fields() {
    use ComponentValue as Value;

    let tree = |value: f32| {
        Value::List(vec![Value::map([
            ("scalar", Value::f64(f64::from(value)).unwrap()),
            ("packed", Value::PackedF32(vec![1.0, value])),
        ])])
    };
    let mut component = ScriptParams {
        params: BTreeMap::from([("tree".into(), tree(0.0))]),
    };
    let schema = ScriptParams::type_schema().unwrap();
    let path = "params.tree".parse().unwrap();
    component
        .prepare_field_write(&path, tree(-0.0), &schema, &mut None)
        .unwrap()
        .expect("aggregate bit changes must produce a write")(&mut component);
    let Value::List(items) = &component.params["tree"] else {
        panic!("expected a list");
    };
    let Value::Map(fields) = &items[0] else {
        panic!("expected a map");
    };
    let Value::F64(scalar) = fields["scalar"] else {
        panic!("expected a scalar");
    };
    let Value::PackedF32(packed) = &fields["packed"] else {
        panic!("expected packed floats");
    };
    assert_eq!(scalar.get().to_bits(), (-0.0_f64).to_bits());
    assert_eq!(packed[1].to_bits(), (-0.0_f32).to_bits());
    assert!(
        component
            .prepare_field_write(&path, tree(-0.0), &schema, &mut None)
            .unwrap()
            .is_none()
    );

    let packed_item = "params.tree[0].packed[1]".parse().unwrap();
    component
        .prepare_field_write(&packed_item, Value::f64(0.0).unwrap(), &schema, &mut None)
        .unwrap()
        .expect("scalar bit changes must produce a write")(&mut component);
    let Value::F64(restored) = component.get_field(&packed_item).unwrap() else {
        panic!("expected a scalar");
    };
    assert_eq!(restored.get().to_bits(), 0.0_f64.to_bits());
}

#[test]
fn derive_exports_attributes_and_declares_dynamic_reference_capabilities() {
    let schema = ScriptParams::type_schema().unwrap();
    let field = &schema.fields()[0];
    assert_eq!(schema.attributes().len(), 3);
    assert_eq!(
        schema.attribute("editor.group"),
        Some(&ComponentValue::String("Combat".into()))
    );
    assert_eq!(
        schema.attribute("editor.order"),
        Some(&ComponentValue::I64(-4))
    );
    assert_eq!(
        schema.attribute("script.export"),
        Some(&ComponentValue::Bool(true))
    );
    assert_eq!(field.attributes().len(), 4);
    assert_eq!(
        field.attribute("editor.widget"),
        Some(&ComponentValue::String("curve".into()))
    );
    assert_eq!(
        field.attribute("editor.step"),
        Some(&ComponentValue::f64(0.25).unwrap())
    );
    assert_eq!(
        field.attribute("script.export"),
        Some(&ComponentValue::Bool(false))
    );
    assert_eq!(
        field.attribute("vendor.mask"),
        Some(&ComponentValue::U64(u64::MAX))
    );
    assert_eq!(
        field.default_value(),
        Some(&ComponentValue::Map(BTreeMap::new()))
    );
    assert_eq!(
        field.shape(),
        &ComponentValueShape::DynamicMap {
            demand: AssetReferenceDemand::Immediate
        }
    );
    assert!(field.has_capability(ComponentCapability::AssetRef));
    assert!(field.has_capability(ComponentCapability::EntityRef));
    let catalog = ComponentSchemaCatalog::from_components([schema]).unwrap();

    #[cfg(feature = "serde")]
    {
        let json = catalog.to_json_string().unwrap();
        let decoded = ComponentSchemaCatalog::from_json_bytes(json.as_bytes()).unwrap();
        assert_eq!(decoded, catalog);
        assert_eq!(decoded.fingerprint(), catalog.fingerprint());
        assert_eq!(decoded.to_json_string().unwrap(), json);
    }
    assert_eq!(catalog.components().len(), 1);
}

#[test]
fn catalog_validates_attribute_keys_and_counts_at_both_scopes() {
    let schema = ScriptParams::type_schema().unwrap();
    for key in [
        "".to_owned(),
        " ".into(),
        "editor\nwidget".into(),
        "editor.widget/override".into(),
        "k".repeat(129),
    ] {
        let component = schema.clone().with_attribute(&key, ComponentValue::Null);
        assert!(matches!(
            component.validate(),
            Err(ComponentRegistryError::InvalidAttributes { field_id: None, .. })
        ));

        let mut component = schema.clone();
        component.fields[0] = component.fields[0]
            .clone()
            .with_attribute(&key, ComponentValue::Null);
        assert!(
            matches!(ComponentSchemaCatalog::from_components([component]),
            Err(ComponentRegistryError::InvalidAttributes { field_id: Some(id), .. }) if id.as_str() == "params")
        );
    }

    let mut component = schema;
    component.attributes.clear();
    let entries = (0..128).map(|i| (format!("vendor.tag{i}"), ComponentValue::Bool(true)));
    component = component.with_attributes(entries.clone());
    component.fields[0].attributes.clear();
    component.fields[0] = component.fields[0].clone().with_attributes(entries);
    component.validate().unwrap();
    assert!(
        component
            .clone()
            .with_attribute("vendor.extra", ComponentValue::Null)
            .validate()
            .is_err()
    );
    component.fields[0] = component.fields[0]
        .clone()
        .with_attribute("vendor.extra", ComponentValue::Null);
    assert!(component.validate().is_err());
}

#[test]
fn attributes_change_metadata_identity() {
    let annotated = ScriptParams::type_schema().unwrap();
    let mut without_component_attributes = annotated.clone();
    without_component_attributes.attributes.clear();
    let mut without_field_attributes = annotated.clone();
    without_field_attributes.fields[0].attributes.clear();
    assert_ne!(
        annotated.schema_hash(),
        without_component_attributes.schema_hash()
    );
    assert_ne!(
        annotated.schema_hash(),
        without_field_attributes.schema_hash()
    );

    #[cfg(feature = "postcard")]
    {
        assert_eq!(
            annotated.postcard_schema_hash(),
            without_component_attributes.postcard_schema_hash()
        );
        assert_eq!(
            annotated.postcard_schema_hash(),
            without_field_attributes.postcard_schema_hash()
        );
    }
}

#[test]
fn dynamic_map_enforces_value_kind_depth_size_and_finiteness() {
    let shape = ComponentValueShape::dynamic_map();
    let nested = nested_lists;
    assert!(shape.accepts_value(&ComponentValue::map([("tree", nested(39))])));
    let list = ComponentValueShape::list(shape.clone());
    assert!(
        list.accepts_value(&ComponentValue::List(vec![ComponentValue::map([(
            "tree",
            nested(38),
        )])]))
    );
    assert_eq!(
        list.validate_value(&ComponentValue::List(vec![ComponentValue::map([(
            "tree",
            nested(39),
        )])]))
        .unwrap_err()
        .kind,
        ComponentShapeErrorKind::DepthLimit
    );
    assert_eq!(
        shape
            .validate_value(&ComponentValue::Bool(false))
            .unwrap_err()
            .kind,
        ComponentShapeErrorKind::ValueKind {
            expected: ComponentValueKind::Map,
            actual: ComponentValueKind::Bool
        }
    );
    for (value, kind) in [
        (nested(40), ComponentShapeErrorKind::DepthLimit),
        (
            ComponentValue::List(vec![ComponentValue::Null; 16_384]),
            ComponentShapeErrorKind::NodeLimit,
        ),
        (
            ComponentValue::String("x".repeat(4 * 1024 * 1024)),
            ComponentShapeErrorKind::ByteLimit,
        ),
        (
            ComponentValue::List(vec![ComponentValue::PackedF32(vec![f32::INFINITY])]),
            ComponentShapeErrorKind::NonFinitePackedFloat,
        ),
    ] {
        let value = ComponentValue::map([("tree", value)]);
        assert_eq!(shape.validate_value(&value).unwrap_err().kind, kind);
    }

    let mut component = ScriptParams {
        params: BTreeMap::from([("tree".into(), ComponentValue::Null)]),
    };
    let root = "params".parse().unwrap();
    let entry = "params.tree".parse().unwrap();
    assert!(component.set_field(&entry, nested(40)).is_err());
    assert_eq!(component.get_field(&entry).unwrap(), ComponentValue::Null);
    assert!(
        component
            .set_field(&root, ComponentValue::Bool(true))
            .is_err()
    );
    let replacement = ComponentValue::map([("tree", nested(39))]);
    component.set_field(&root, replacement.clone()).unwrap();
    assert_eq!(component.get_field(&root).unwrap(), replacement);
    let encoded = component.encode_component().unwrap();
    assert_eq!(
        ScriptParams::decode_component((&encoded).into()).unwrap(),
        component
    );
}

#[derive(Component, Schema)]
#[schema(id = "game.AttributeBoundaries", version = 1, attr(
    "i8.min" = -128i8, "i16.min" = -32768i16,
    "i32.min" = -2147483648i32, "i64.min" = -9223372036854775808i64,
    "float" = -0.25f32, "integer.float" = 2f32,
))]
struct AttributeBoundaries;

#[test]
fn attribute_literals_preserve_signed_minima_and_f32_values() {
    let schema = AttributeBoundaries::type_schema().unwrap();
    for (name, minimum) in [
        ("i8.min", i64::from(i8::MIN)),
        ("i16.min", i64::from(i16::MIN)),
        ("i32.min", i64::from(i32::MIN)),
        ("i64.min", i64::MIN),
    ] {
        assert_eq!(schema.attribute(name), Some(&ComponentValue::I64(minimum)));
    }
    assert_eq!(
        schema.attribute("float"),
        Some(&ComponentValue::f64(-0.25).unwrap())
    );
    assert_eq!(
        schema.attribute("integer.float"),
        Some(&ComponentValue::f64(2.0).unwrap())
    );
}

#[cfg(feature = "serde")]
#[test]
fn schema_attribute_decoding_stops_at_shared_limits_in_both_tag_orders() {
    use nara_reflect::{ComponentFieldSchema, ComponentSchema};

    let mut schema = ScriptParams::type_schema().unwrap();
    schema.attributes.clear();
    schema.fields[0].attributes.clear();
    let component_json = serde_json::to_string(&schema).unwrap();
    let field_json = serde_json::to_string(&schema.fields()[0]).unwrap();
    let insert = |json: &str, attrs: &str| {
        format!(
            r#"{},"attributes":{{{attrs}}}}}"#,
            json.strip_suffix('}').unwrap()
        )
    };
    let list = format!(r#"[{}false]"#, r#"{"type":"null"},"#.repeat(16_383));
    let packed = format!(r#"[{}false]"#, "65536,".repeat(1_048_576));
    let deep = serde_json::to_string(&nested_lists(40)).unwrap();
    let text = "x".repeat(2 * 1024 * 1024);
    for (attributes, limit) in [
        (
            format!(r#""vendor.list":{{"type":"list","value":{list}}}"#),
            "NodeLimit",
        ),
        (
            format!(r#""vendor.list":{{"value":{list},"type":"list"}}"#),
            "NodeLimit",
        ),
        (format!(r#""vendor.depth":{deep}"#), "DepthLimit"),
        (
            format!(r#""vendor.packed":{{"type":"packed_u32","value":{packed}}}"#),
            "ByteLimit",
        ),
        (
            format!(r#""vendor.packed":{{"value":{packed},"type":"packed_u32"}}"#),
            "ByteLimit",
        ),
        (
            format!(
                r#""vendor.one":{{"type":"string","value":"{text}"}},"vendor.two":{{"value":"{text}","type":"string"}}"#
            ),
            "ByteLimit",
        ),
    ] {
        for error in [
            serde_json::from_str::<ComponentSchema>(&insert(&component_json, &attributes))
                .unwrap_err(),
            serde_json::from_str::<ComponentFieldSchema>(&insert(&field_json, &attributes))
                .unwrap_err(),
        ] {
            assert!(error.to_string().contains(limit), "{error}");
        }
    }
}

#[cfg(feature = "postcard")]
#[test]
fn native_dynamic_map_decode_enforces_node_and_packed_byte_limits() {
    for (leaf, accepted) in [
        (
            ComponentValue::List(vec![ComponentValue::Null; 16_382]),
            true,
        ),
        (
            ComponentValue::List(vec![ComponentValue::Null; 16_383]),
            false,
        ),
        (ComponentValue::PackedU32(vec![0; 1_048_573]), true),
        (ComponentValue::PackedU32(vec![0; 1_048_574]), false),
    ] {
        let wire = ComponentValue::map([("slot", leaf)]);
        let payload = postcard::to_stdvec(&wire).unwrap();
        assert_eq!(ScriptParams::decode_postcard(&payload).is_ok(), accepted);
    }
}

#[cfg(feature = "postcard")]
#[test]
fn dynamic_map_fields_share_one_postcard_element_budget() {
    #[derive(Component, Debug, PartialEq, Schema)]
    #[schema(id = "game.MapBudget", version = 1)]
    struct MapBudget {
        first: BTreeMap<String, ComponentValue>,
        second: BTreeMap<String, ComponentValue>,
        third: BTreeMap<String, ComponentValue>,
        fourth: BTreeMap<String, ComponentValue>,
        fifth: BTreeMap<String, ComponentValue>,
    }

    fn map(elements: usize) -> BTreeMap<String, ComponentValue> {
        BTreeMap::from([(
            "outer".into(),
            ComponentValue::map([(
                "inner",
                ComponentValue::List(vec![ComponentValue::Null; elements - 2]),
            )]),
        )])
    }

    let schema = MapBudget::type_schema().unwrap();
    for extra in [0, 1] {
        let component = MapBudget {
            first: map(16_383),
            second: map(16_383),
            third: map(16_383),
            fourth: map(16_383),
            fifth: map(4 + extra),
        };
        let bytes: Vec<u8> = [
            &component.first,
            &component.second,
            &component.third,
            &component.fourth,
            &component.fifth,
        ]
        .into_iter()
        .flat_map(|map| postcard::to_stdvec(&ComponentValue::Map(map.clone())).unwrap())
        .collect();
        let authored = component.encode_component().unwrap();
        let native = component.encode_postcard();
        let dynamic = schema.encode_postcard_value(&authored);
        let decoded = MapBudget::decode_postcard(&bytes);
        if extra == 0 {
            assert_eq!(native.unwrap(), bytes);
            assert_eq!(dynamic.unwrap(), bytes);
            assert_eq!(decoded.unwrap(), component);
        } else {
            for error in [
                native.unwrap_err(),
                dynamic.unwrap_err(),
                decoded.unwrap_err(),
            ] {
                assert!(
                    error
                        .to_string()
                        .contains("collection element budget exceeded"),
                    "{error}"
                );
            }
        }
    }
}

#[cfg(feature = "postcard")]
#[test]
fn native_dynamic_maps_require_canonical_key_order_at_every_level() {
    let inner =
        || ComponentValue::map([("abc", ComponentValue::Null), ("xyz", ComponentValue::Null)]);
    for value in [
        inner(),
        ComponentValue::map([("nested", ComponentValue::List(vec![inner()]))]),
    ] {
        let mut bytes = postcard::to_stdvec(&value).unwrap();
        assert!(ScriptParams::decode_postcard(&bytes).is_ok());
        let start = bytes.windows(3).position(|key| key == b"abc").unwrap();
        let end = bytes.windows(3).position(|key| key == b"xyz").unwrap();
        for offset in 0..3 {
            bytes.swap(start + offset, end + offset);
        }
        assert!(ScriptParams::decode_postcard(&bytes).is_err());
        let (decoded, tail) =
            nara_reflect::runtime_wire::decode_postcard_prefix::<ComponentValue>(&bytes).unwrap();
        assert_eq!(decoded, value);
        assert!(tail.is_empty());
    }
}

#[cfg(feature = "postcard")]
#[test]
fn native_dynamic_map_postcard_matches_catalog_encoding_and_reference_visits() {
    use nara_core::source::AssetProductRef;
    use nara_reflect::PostcardReference;

    let asset = "00000000-0000-0000-0000-000000000101".parse().unwrap();
    let entity = "00000000-0000-0000-0000-000000000201".parse().unwrap();
    let component = ScriptParams {
        params: BTreeMap::from([
            ("asset".into(), ComponentValue::AssetReference(asset)),
            (
                "nested".into(),
                ComponentValue::List(vec![ComponentValue::map([(
                    "target",
                    ComponentValue::EntityReference(entity),
                )])]),
            ),
            ("speed".into(), ComponentValue::f64(2.5).unwrap()),
        ]),
    };
    let bytes = component.encode_postcard().unwrap();
    let value = component.encode_component().unwrap();
    let mut authored = Vec::new();
    assert_eq!(
        ScriptParams::type_schema()
            .unwrap()
            .encode_postcard_value_with_references(&value, |reference| authored.push(reference))
            .unwrap(),
        bytes
    );
    let decoded = ScriptParams::decode_postcard(&bytes).unwrap();
    assert_eq!(decoded, component);
    let mut native = Vec::new();
    decoded
        .visit_postcard_references(&mut |reference| native.push(reference))
        .unwrap();
    assert_eq!(
        native,
        [
            PostcardReference::immediate_asset(AssetProductRef::primary(asset)),
            PostcardReference::Entity(entity)
        ]
    );
    assert_eq!(native, authored);
}
