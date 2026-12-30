use nara_editor_core::value_draft::{ValueDraft, parse_scalar, supported};
use nara_reflect::{
    ComponentFieldId, ComponentNumericDomain, ComponentShapeMember, ComponentValue,
    ComponentValueKind, ComponentValueShape, decode_asset_reference_value,
};

#[test]
fn new_children_require_explicit_values_and_complete_record_members() {
    for kind in [
        ComponentValueKind::Bool,
        ComponentValueKind::I64,
        ComponentValueKind::String,
    ] {
        let shape = ComponentValueShape::scalar(kind);
        assert!(ValueDraft::new(&shape).value(&shape).is_err());
    }
    let shape = ComponentValueShape::record([
        (
            "x".into(),
            ComponentValueShape::scalar(ComponentValueKind::F64)
                .with_numeric_domain(ComponentNumericDomain::F32),
        ),
        (
            "y".into(),
            ComponentValueShape::scalar(ComponentValueKind::F64)
                .with_numeric_domain(ComponentNumericDomain::F32),
        ),
    ]);
    let mut draft = ValueDraft::new(&shape);
    let ValueDraft::Record { members, .. } = &mut draft else {
        panic!("record draft");
    };
    members[0].1 = ValueDraft::Text {
        text: "1".into(),
        entered: true,
    };
    assert!(draft.value(&shape).is_err());
    let ValueDraft::Record { members, .. } = &mut draft else {
        panic!("record draft");
    };
    members[1].1 = ValueDraft::Text {
        text: "1e100".into(),
        entered: true,
    };
    assert!(draft.value(&shape).is_err());
    let empty = ComponentValueShape::record([]);
    assert!(ValueDraft::new(&empty).value(&empty).is_err());
}

#[test]
fn entity_references_can_be_edited_inside_records() {
    assert!(supported(&ComponentValueShape::optional(
        ComponentValueShape::record([("child".into(), ComponentValueShape::EntityRef)])
    )));
    assert!(!supported(&ComponentValueShape::optional(
        ComponentValueShape::record([(
            "child".into(),
            ComponentValueShape::opaque(ComponentValueKind::Map),
        )])
    )));
}

#[test]
fn keyed_record_lists_remain_outside_scalar_collection_controls() {
    let item = ComponentValueShape::record_members([ComponentShapeMember::new(
        "id",
        ComponentValueKind::String,
    )
    .with_id(ComponentFieldId::new("item-id"))]);
    assert!(!supported(&ComponentValueShape::list(item.clone())));
    assert!(!supported(&ComponentValueShape::keyed_list(
        item,
        ComponentFieldId::new("item-id"),
    )));
}

#[test]
fn entity_reference_draft_round_trips_and_edits_non_nil_uuids() {
    let shape = ComponentValueShape::EntityRef;
    let original_text = "cc91a0c8-e2b4-42ae-9d78-3481b9f34d65";
    let original = ComponentValue::EntityReference(original_text.parse().unwrap());
    let mut draft = ValueDraft::from_value(&shape, Some(&original));
    assert_eq!(draft.copy_text(), original_text);
    assert_eq!(draft.value(&shape).unwrap(), original);
    let ValueDraft::Text { text, .. } = &mut draft else {
        panic!("reference draft");
    };
    let other = "2f0d71c7-14fc-4ed4-b48b-1c61bba8b97f";
    *text = format!(" {other} ");
    assert_eq!(
        draft.value(&shape).unwrap(),
        ComponentValue::EntityReference(other.parse().unwrap())
    );
    for input in ["", "target", "00000000-0000-0000-0000-000000000000"] {
        assert!(parse_scalar(&shape, input).is_err());
    }
}

#[test]
fn asset_reference_drafts_preserve_source_and_explicit_product_ids() {
    use nara_reflect::AssetReferenceDemand::Immediate;

    let source = "cc91a0c8-e2b4-42ae-9d78-3481b9f34d65";
    let value = ComponentValue::AssetReference(source.parse().unwrap());
    for shape in [
        ComponentValueShape::asset_ref(Immediate),
        ComponentValueShape::stable_asset_ref(Immediate),
    ] {
        let draft = ValueDraft::from_value(&shape, Some(&value));
        assert_eq!(draft.copy_text(), source);
        assert_eq!(draft.value(&shape).unwrap(), value);
        assert_eq!(parse_scalar(&shape, &format!(" {source} ")).unwrap(), value);
        for text in [
            "bundle.json",
            "product:cc91a0c8-e2b4-42ae-9d78-3481b9f34d65/00000000-0000-0000-0000-000000000000",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert!(parse_scalar(&shape, text).is_err(), "{text}");
        }
    }

    let asset = ComponentValueShape::asset_ref(Immediate);
    let stable = ComponentValueShape::stable_asset_ref(Immediate);
    for product in ["primary", "d9ebd8af-99ad-5d17-9ad4-4a4bbd06c18d"] {
        let text = format!("product:{source}/{product}");
        let value = parse_scalar(&asset, &text).unwrap();
        let reference = decode_asset_reference_value(&value)
            .unwrap()
            .as_product()
            .unwrap();
        assert_eq!(reference.source_id().to_string(), source);
        assert_eq!(reference.product().to_string(), product);
        let draft = ValueDraft::from_value(&asset, Some(&value));
        assert_eq!(draft.copy_text(), text);
        assert_eq!(draft.value(&asset).unwrap(), value);
        assert!(parse_scalar(&stable, &text).is_err());
    }
}

#[test]
fn optional_packed_arrays_distinguish_none_from_some_empty() {
    use nara_editor_core::value_draft::array_text;
    for (kind, empty) in [
        (
            ComponentValueKind::PackedU32,
            ComponentValue::PackedU32(vec![]),
        ),
        (
            ComponentValueKind::PackedF32,
            ComponentValue::PackedF32(vec![]),
        ),
    ] {
        let inner = ComponentValueShape::scalar(kind);
        assert!(array_text(&inner));
        let shape = ComponentValueShape::optional(inner);
        assert!(!array_text(&shape));
        for value in [ComponentValue::Null, empty] {
            let draft = ValueDraft::from_value(&shape, Some(&value));
            assert!(matches!(draft, ValueDraft::Optional { .. }));
            assert_eq!(draft.value(&shape).unwrap(), value);
        }
    }
}
