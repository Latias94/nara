use nara_asset::{AssetProductIdentityError, AssetProductRef, ImportedProductId, StableAssetId};
use uuid::Uuid;

#[cfg(feature = "serde")]
const SOURCE: &str = "919617ea-c89c-4f83-9cce-b084de435a83";
#[cfg(feature = "serde")]
const PRODUCT: &str = "011a8cc0-343a-4b95-8adb-3aa6d81977ed";

#[test]
fn equal_auxiliary_ids_remain_scoped_to_their_source() {
    let product =
        ImportedProductId::parse_subproduct("011a8cc0-343a-4b95-8adb-3aa6d81977ed").unwrap();
    let first = StableAssetId::parse_str("919617ea-c89c-4f83-9cce-b084de435a83").unwrap();
    let second = StableAssetId::parse_str("7214561b-ae28-454f-888b-fd049235d212").unwrap();
    assert_ne!(
        AssetProductRef::new(first, product).unwrap(),
        AssetProductRef::new(second, product).unwrap()
    );
    assert_ne!(product, ImportedProductId::PRIMARY);
    assert_eq!(
        AssetProductRef::new(first, product).unwrap().source(),
        first
    );
    assert_eq!(
        AssetProductRef::new(first, product).unwrap().product(),
        product
    );
}

#[test]
fn nil_and_noncanonical_product_ids_never_alias_primary() {
    for invalid in [
        "00000000-0000-0000-0000-000000000000",
        "011A8CC0-343A-4B95-8ADB-3AA6D81977ED",
        "011a8cc0343a4b958adb3aa6d81977ed",
        "primary",
    ] {
        assert!(ImportedProductId::parse_subproduct(invalid).is_err());
    }
    assert_eq!(
        ImportedProductId::subproduct(Uuid::nil()),
        Err(AssetProductIdentityError::NilProduct)
    );
    assert_eq!(
        AssetProductRef::new(
            StableAssetId::from_uuid(Uuid::nil()),
            ImportedProductId::PRIMARY
        ),
        Err(AssetProductIdentityError::NilSource)
    );
}

#[cfg(feature = "serde")]
#[test]
fn product_id_records_round_trip_json_and_ron() {
    for (product, json, ron) in [
        (
            ImportedProductId::PRIMARY,
            r#"{"kind":"primary"}"#.to_owned(),
            r#"(kind:"primary")"#.to_owned(),
        ),
        (
            ImportedProductId::parse_subproduct(PRODUCT).unwrap(),
            format!(r#"{{"kind":"subproduct","id":"{PRODUCT}"}}"#),
            format!(r#"(kind:"subproduct",id:"{PRODUCT}")"#),
        ),
    ] {
        assert_eq!(serde_json::to_string(&product).unwrap(), json);
        assert_eq!(
            serde_json::from_str::<ImportedProductId>(&json).unwrap(),
            product
        );
        assert_eq!(ron::to_string(&product).unwrap(), ron);
        assert_eq!(ron::from_str::<ImportedProductId>(&ron).unwrap(), product);
        let named = ron::ser::to_string_pretty(
            &product,
            ron::ser::PrettyConfig::default().struct_names(true),
        )
        .unwrap();
        assert_eq!(ron::from_str::<ImportedProductId>(&named).unwrap(), product);
    }
    let auxiliary = ImportedProductId::parse_subproduct(PRODUCT).unwrap();
    assert_eq!(
        serde_json::from_str::<ImportedProductId>(&format!(
            r#"{{"id":"{PRODUCT}","kind":"subproduct"}}"#
        ),)
        .unwrap(),
        auxiliary,
    );
    assert_eq!(
        ron::from_str::<ImportedProductId>(&format!(r#"(id:"{PRODUCT}",kind:"subproduct")"#),)
            .unwrap(),
        auxiliary,
    );
}

#[cfg(feature = "serde")]
#[test]
fn product_id_records_reject_sequences_unknown_and_duplicate_fields() {
    for json in [
        r#"["primary"]"#.to_owned(),
        r#"{"kind":"primary","unknown":true}"#.to_owned(),
        r#"{"kind":"primary","id":null}"#.to_owned(),
        format!(r#"{{"kind":"primary","id":"{PRODUCT}"}}"#),
        r#"{"kind":"primary","kind":"primary"}"#.to_owned(),
        format!(r#"{{"kind":"subproduct","id":"{PRODUCT}","id":"{PRODUCT}"}}"#),
        r#"{"kind":"subproduct"}"#.to_owned(),
        r#"{"kind":"unknown"}"#.to_owned(),
    ] {
        assert!(
            serde_json::from_str::<ImportedProductId>(&json).is_err(),
            "{json}"
        );
    }
    for ron in [
        r#"["primary"]"#.to_owned(),
        r#"("primary")"#.to_owned(),
        r#"(kind:"primary",unknown:true)"#.to_owned(),
        r#"(kind:"primary",id:None)"#.to_owned(),
        format!(r#"(kind:"primary",id:"{PRODUCT}")"#),
        r#"(kind:"primary",kind:"primary")"#.to_owned(),
        format!(r#"(kind:"subproduct",id:"{PRODUCT}",id:"{PRODUCT}")"#),
        r#"(kind:"subproduct")"#.to_owned(),
        r#"(kind:"unknown")"#.to_owned(),
    ] {
        assert!(ron::from_str::<ImportedProductId>(&ron).is_err(), "{ron}");
    }
    for invalid in [
        "00000000-0000-0000-0000-000000000000",
        "011A8CC0-343A-4B95-8ADB-3AA6D81977ED",
        "011a8cc0343a4b958adb3aa6d81977ed",
    ] {
        let json = format!(r#"{{"kind":"subproduct","id":"{invalid}"}}"#);
        let ron = format!(r#"(kind:"subproduct",id:"{invalid}")"#);
        assert!(
            serde_json::from_str::<ImportedProductId>(&json).is_err(),
            "{json}"
        );
        assert!(ron::from_str::<ImportedProductId>(&ron).is_err(), "{ron}");
    }
}

#[cfg(feature = "serde")]
#[test]
fn product_reference_records_round_trip_json_and_ron() {
    let source = StableAssetId::parse_str(SOURCE).unwrap();
    for (product, json_product, ron_product) in [
        (
            ImportedProductId::PRIMARY,
            r#"{"kind":"primary"}"#.to_owned(),
            r#"(kind:"primary")"#.to_owned(),
        ),
        (
            ImportedProductId::parse_subproduct(PRODUCT).unwrap(),
            format!(r#"{{"kind":"subproduct","id":"{PRODUCT}"}}"#),
            format!(r#"(kind:"subproduct",id:"{PRODUCT}")"#),
        ),
    ] {
        let reference = AssetProductRef::new(source, product).unwrap();
        let json = format!(r#"{{"source":"{SOURCE}","product":{json_product}}}"#);
        let ron = format!(r#"(source:"{SOURCE}",product:{ron_product})"#);
        assert_eq!(serde_json::to_string(&reference).unwrap(), json);
        assert_eq!(
            serde_json::from_str::<AssetProductRef>(&json).unwrap(),
            reference
        );
        assert_eq!(ron::to_string(&reference).unwrap(), ron);
        assert_eq!(ron::from_str::<AssetProductRef>(&ron).unwrap(), reference);
        let reordered_json = format!(r#"{{"product":{json_product},"source":"{SOURCE}"}}"#);
        let reordered_ron = format!(r#"(product:{ron_product},source:"{SOURCE}")"#);
        assert_eq!(
            serde_json::from_str::<AssetProductRef>(&reordered_json).unwrap(),
            reference,
        );
        assert_eq!(
            ron::from_str::<AssetProductRef>(&reordered_ron).unwrap(),
            reference
        );
        let named = ron::ser::to_string_pretty(
            &reference,
            ron::ser::PrettyConfig::default().struct_names(true),
        )
        .unwrap();
        assert_eq!(ron::from_str::<AssetProductRef>(&named).unwrap(), reference);
    }
}

#[cfg(feature = "serde")]
#[test]
fn product_reference_records_reject_sequences_unknown_and_duplicate_fields() {
    for json in [
        format!(r#"["{SOURCE}",{{"kind":"primary"}}]"#),
        format!(r#"{{"source":"{SOURCE}","product":["primary"]}}"#),
        format!(r#"{{"source":"{SOURCE}","product":{{"kind":"primary"}},"unknown":true}}"#),
        format!(r#"{{"source":"{SOURCE}","source":"{SOURCE}","product":{{"kind":"primary"}}}}"#),
        format!(
            r#"{{"source":"{SOURCE}","product":{{"kind":"primary"}},"product":{{"kind":"primary"}}}}"#
        ),
        format!(r#"{{"source":"{SOURCE}"}}"#),
        r#"{"product":{"kind":"primary"}}"#.to_owned(),
    ] {
        assert!(
            serde_json::from_str::<AssetProductRef>(&json).is_err(),
            "{json}"
        );
    }
    for ron in [
        format!(r#"["{SOURCE}",(kind:"primary")]"#),
        format!(r#"("{SOURCE}",(kind:"primary"))"#),
        format!(r#"(source:"{SOURCE}",product:["primary"])"#),
        format!(r#"(source:"{SOURCE}",product:(kind:"primary"),unknown:true)"#),
        format!(r#"(source:"{SOURCE}",source:"{SOURCE}",product:(kind:"primary"))"#),
        format!(r#"(source:"{SOURCE}",product:(kind:"primary"),product:(kind:"primary"))"#),
        format!(r#"(source:"{SOURCE}")"#),
        r#"(product:(kind:"primary"))"#.to_owned(),
    ] {
        assert!(ron::from_str::<AssetProductRef>(&ron).is_err(), "{ron}");
    }
    for invalid in [
        "00000000-0000-0000-0000-000000000000",
        "919617EA-C89C-4F83-9CCE-B084DE435A83",
        "919617eac89c4f839cceb084de435a83",
    ] {
        let json = format!(r#"{{"source":"{invalid}","product":{{"kind":"primary"}}}}"#);
        let ron = format!(r#"(source:"{invalid}",product:(kind:"primary"))"#);
        assert!(
            serde_json::from_str::<AssetProductRef>(&json).is_err(),
            "{json}"
        );
        assert!(ron::from_str::<AssetProductRef>(&ron).is_err(), "{ron}");
    }
}

#[cfg(feature = "serde")]
#[test]
fn product_reference_wire_rejects_ambiguous_or_unknown_identity_fields() {
    let source = "919617ea-c89c-4f83-9cce-b084de435a83";
    let product = "011a8cc0-343a-4b95-8adb-3aa6d81977ed";
    let reference = AssetProductRef::new(
        StableAssetId::parse_str(source).unwrap(),
        ImportedProductId::parse_subproduct(product).unwrap(),
    )
    .unwrap();
    let encoded = serde_json::to_string(&reference).unwrap();
    assert_eq!(
        serde_json::from_str::<AssetProductRef>(&encoded).unwrap(),
        reference
    );
    for invalid in [
        serde_json::json!({"source": source, "product": {"kind": "primary", "id": product}}),
        serde_json::json!({"source": source, "product": {"kind": "subproduct"}}),
        serde_json::json!({"source": source, "product": {"kind": "label", "id": product}}),
        serde_json::json!({"source": source, "product": {"kind": "primary"}, "path": "hint"}),
        serde_json::json!({"source": source.to_uppercase(), "product": {"kind": "primary"}}),
        serde_json::json!({"source": "00000000-0000-0000-0000-000000000000", "product": {"kind": "primary"}}),
    ] {
        assert!(serde_json::from_value::<AssetProductRef>(invalid).is_err());
    }
}
