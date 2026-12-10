use super::*;

const SOURCE: &str = "919617ea-c89c-4f83-9cce-b084de435a83";
#[cfg(feature = "serde")]
const OTHER_SOURCE: &str = "7214561b-ae28-454f-888b-fd049235d212";
const PRODUCT: &str = "011a8cc0-343a-4b95-8adb-3aa6d81977ed";

fn product_reference(source: &str, product: ImportedProductId) -> AssetProductRef {
    AssetProductRef::new(StableAssetId::parse_str(source).unwrap(), product).unwrap()
}

#[test]
fn complete_product_selection_is_preserved_by_constructors_and_accessors() {
    let primary = product_reference(SOURCE, ImportedProductId::PRIMARY);
    let auxiliary = product_reference(
        SOURCE,
        ImportedProductId::parse_subproduct(PRODUCT).unwrap(),
    );
    let path = AssetRef::path("bundles/text.bundle").unwrap();
    let stable = AssetRef::stable_id(SOURCE).unwrap();

    assert!(path.is_primary());
    assert!(stable.is_primary());
    assert_eq!(path.as_path().unwrap().as_str(), "bundles/text.bundle");
    assert_eq!(path.as_stable_id(), None);
    assert_eq!(stable.as_stable_id(), Some(primary.source()));
    assert_eq!(stable.as_path(), None);
    assert_eq!(path.as_product(), None);
    assert_eq!(stable.as_product(), None);
    for reference in [primary, auxiliary] {
        let asset_ref = AssetRef::product(reference);
        assert_eq!(asset_ref, AssetRef::from(reference));
        assert_eq!(asset_ref.as_product(), Some(reference));
        assert_eq!(asset_ref.as_path(), None);
        assert_eq!(asset_ref.as_stable_id(), None);
        assert_eq!(asset_ref.is_primary(), reference == primary);
    }
    assert_ne!(AssetRef::product(primary), stable);
}

#[test]
fn product_diagnostics_include_the_complete_bounded_identity() {
    let auxiliary = ImportedProductId::parse_subproduct(PRODUCT).unwrap();
    assert_eq!(
        AssetRef::product(product_reference(SOURCE, auxiliary)).to_string(),
        format!("product:{SOURCE}/{PRODUCT}")
    );
    assert_eq!(
        AssetRef::product(product_reference(SOURCE, ImportedProductId::PRIMARY)).to_string(),
        format!("product:{SOURCE}/primary")
    );
}

#[cfg(feature = "serde")]
#[test]
fn asset_reference_records_round_trip_json_and_ron() {
    let auxiliary = ImportedProductId::parse_subproduct(PRODUCT).unwrap();
    for reference in [
        AssetRef::path("textures/terrain.png").unwrap(),
        AssetRef::stable_id(SOURCE).unwrap(),
        AssetRef::product(product_reference(SOURCE, ImportedProductId::PRIMARY)),
        AssetRef::product(product_reference(SOURCE, auxiliary)),
    ] {
        let json = serde_json::to_string(&reference).unwrap();
        assert_eq!(serde_json::from_str::<AssetRef>(&json).unwrap(), reference);
        let ron = ron::to_string(&reference).unwrap();
        assert_eq!(ron::from_str::<AssetRef>(&ron).unwrap(), reference);
        let named = ron::ser::to_string_pretty(
            &reference,
            ron::ser::PrettyConfig::default().struct_names(true),
        )
        .unwrap();
        assert_eq!(ron::from_str::<AssetRef>(&named).unwrap(), reference);
    }
    assert_eq!(
        ron::to_string(&AssetRef::path("textures/terrain.png").unwrap()).unwrap(),
        r#"(kind:"path",value:"textures/terrain.png")"#,
    );
    let reordered = format!(
        r#"(value:(product:(id:"{PRODUCT}",kind:"subproduct"),source:"{SOURCE}"),kind:"product")"#
    );
    assert_eq!(
        ron::from_str::<AssetRef>(&reordered).unwrap(),
        AssetRef::product(product_reference(SOURCE, auxiliary)),
    );
}

#[cfg(feature = "serde")]
#[test]
fn asset_reference_ron_records_reject_sequences_unknown_and_duplicate_fields() {
    for wire in [
        r#"["path","textures/terrain.png"]"#.to_owned(),
        r#"("path","textures/terrain.png")"#.to_owned(),
        r#"(kind:"path",value:["textures/terrain.png"])"#.to_owned(),
        r#"(kind:"path",value:"textures/terrain.png",unknown:true)"#.to_owned(),
        r#"(kind:"path",kind:"path",value:"textures/terrain.png")"#.to_owned(),
        r#"(kind:"path",value:"textures/terrain.png",value:"textures/other.png")"#.to_owned(),
        r#"(kind:"path")"#.to_owned(),
        r#"(value:"textures/terrain.png")"#.to_owned(),
        r#"(kind:"unknown",value:"textures/terrain.png")"#.to_owned(),
        format!(r#"(kind:"product",value:"{SOURCE}")"#),
        format!(r#"(kind:"product",value:["{SOURCE}",(kind:"primary")])"#),
        format!(r#"(kind:"product",value:(source:"{SOURCE}",product:["primary"]))"#),
        format!(
            r#"(kind:"product",value:(source:"{SOURCE}",product:(kind:"primary"),unknown:true))"#
        ),
        format!(
            r#"(kind:"product",value:(source:"{SOURCE}",product:(kind:"primary",unknown:true)))"#
        ),
        format!(
            r#"(kind:"product",value:(source:"{SOURCE}",source:"{OTHER_SOURCE}",product:(kind:"primary")))"#
        ),
        format!(
            r#"(kind:"product",value:(source:"{SOURCE}",product:(kind:"subproduct",id:"{PRODUCT}",id:"{PRODUCT}")))"#
        ),
    ] {
        assert!(ron::from_str::<AssetRef>(&wire).is_err(), "{wire}");
    }
}

#[cfg(feature = "serde")]
#[test]
fn product_reference_wire_round_trips_canonical_source_scoped_selections() {
    let auxiliary = ImportedProductId::parse_subproduct(PRODUCT).unwrap();
    let mut references = std::collections::HashSet::new();
    for source in [SOURCE, OTHER_SOURCE] {
        for (product, product_wire) in [
            (
                ImportedProductId::PRIMARY,
                serde_json::json!({"kind": "primary"}),
            ),
            (
                auxiliary,
                serde_json::json!({"kind": "subproduct", "id": PRODUCT}),
            ),
        ] {
            let asset_ref = AssetRef::product(product_reference(source, product));
            let expected = serde_json::json!({
                "kind": "product",
                "value": {"source": source, "product": product_wire},
            });
            let encoded = serde_json::to_string(&asset_ref).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&encoded).unwrap(),
                expected
            );
            assert_eq!(
                serde_json::from_str::<AssetRef>(&encoded).unwrap(),
                asset_ref
            );
            assert_eq!(
                serde_json::from_value::<AssetRef>(expected).unwrap(),
                asset_ref
            );
            assert!(references.insert(asset_ref));
        }
    }
    assert_eq!(references.len(), 4);
    let reordered = format!(
        r#"{{"value":{{"product":{{"id":"{PRODUCT}","kind":"subproduct"}},"source":"{SOURCE}"}},"kind":"product"}}"#
    );
    assert_eq!(
        serde_json::from_str::<AssetRef>(&reordered).unwrap(),
        AssetRef::product(product_reference(SOURCE, auxiliary))
    );
}

#[cfg(feature = "serde")]
#[test]
fn product_reference_wire_rejects_unknown_fields_and_malformed_payloads() {
    use serde_json::json;

    for value in [
        json!(null),
        json!(true),
        json!(7),
        json!(SOURCE),
        json!([]),
        json!([SOURCE, {"kind": "primary"}]),
        json!({}),
        json!({"source": SOURCE}),
        json!({"product": {"kind": "primary"}}),
        json!({"source": SOURCE, "product": "primary"}),
        json!({"source": SOURCE, "product": ["primary"]}),
        json!({"source": SOURCE, "product": null}),
        json!({"source": SOURCE, "product": {"kind": "label", "id": PRODUCT}}),
        json!({"source": SOURCE, "product": {"kind": "subproduct"}}),
        json!({"source": SOURCE, "product": {"kind": "primary", "id": PRODUCT}}),
        json!({"source": SOURCE, "product": {"kind": "subproduct", "id": PRODUCT, "name": "hint"}}),
        json!({"source": SOURCE, "product": {"kind": "primary"}, "path": "hint"}),
        json!({"source": SOURCE.to_uppercase(), "product": {"kind": "primary"}}),
        json!({"source": "00000000-0000-0000-0000-000000000000", "product": {"kind": "primary"}}),
        json!({"source": SOURCE, "product": {"kind": "subproduct", "id": PRODUCT.to_uppercase()}}),
        json!({"source": SOURCE, "product": {"kind": "subproduct", "id": "00000000-0000-0000-0000-000000000000"}}),
    ] {
        let wire = json!({"kind": "product", "value": value});
        assert!(
            serde_json::from_value::<AssetRef>(wire.clone()).is_err(),
            "{wire}"
        );
    }
    let value = json!({"source": SOURCE, "product": {"kind": "primary"}});
    for wire in [
        json!({"kind": "unknown", "value": value}),
        json!({"kind": "product"}),
        json!({"kind": "product", "value": value, "path": "hint"}),
        json!({"kind": "product", "value": value, "version": 1}),
        json!(["product", value]),
    ] {
        assert!(
            serde_json::from_value::<AssetRef>(wire.clone()).is_err(),
            "{wire}"
        );
    }
    for wire in [
        format!(r#"{{"kind":"product","kind":"product","value":{value}}}"#),
        format!(r#"{{"kind":"product","value":{value},"value":{value}}}"#),
        format!(
            r#"{{"kind":"product","value":{{"source":"{SOURCE}","source":"{OTHER_SOURCE}","product":{{"kind":"primary"}}}}}}"#
        ),
    ] {
        assert!(serde_json::from_str::<AssetRef>(&wire).is_err(), "{wire}");
    }
}

#[cfg(feature = "serde")]
#[test]
fn path_and_stable_reference_wire_and_validation_remain_primary() {
    for (asset_ref, wire) in [
        (
            AssetRef::path("bundles/text.bundle").unwrap(),
            serde_json::json!({"kind": "path", "value": "bundles/text.bundle"}),
        ),
        (
            AssetRef::stable_id(SOURCE).unwrap(),
            serde_json::json!({"kind": "stable_id", "value": SOURCE}),
        ),
    ] {
        assert!(asset_ref.is_primary());
        assert_eq!(serde_json::to_value(&asset_ref).unwrap(), wire);
        assert_eq!(serde_json::from_value::<AssetRef>(wire).unwrap(), asset_ref);
    }
    assert_eq!(
        serde_json::from_value::<AssetRef>(serde_json::json!({
            "kind": "stable_id", "value": SOURCE.to_uppercase(),
        }))
        .unwrap(),
        AssetRef::stable_id(SOURCE).unwrap()
    );
    for wire in [
        serde_json::json!({"kind": "path", "value": "../outside"}),
        serde_json::json!({"kind": "stable_id", "value": "invalid"}),
        serde_json::json!({"kind": "path", "value": {"source": SOURCE}}),
        serde_json::json!({"kind": "stable_id", "value": {"source": SOURCE}}),
        serde_json::json!({"kind": "path", "value": "text.bundle", "unknown": true}),
    ] {
        assert!(
            serde_json::from_value::<AssetRef>(wire.clone()).is_err(),
            "{wire}"
        );
    }
}
