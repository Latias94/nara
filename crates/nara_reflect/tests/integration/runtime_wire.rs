use nara_reflect::ComponentValueKind;

#[cfg(feature = "postcard")]
use nara_reflect::ComponentValue;

#[cfg(feature = "serde")]
#[test]
fn json_component_value_kind_is_a_snake_case_string() {
    let kind = ComponentValueKind::PackedF32;
    let json = serde_json::to_string(&kind).unwrap();
    assert_eq!(json, r#""packed_f32""#);
    assert_eq!(
        serde_json::from_str::<ComponentValueKind>(&json).unwrap(),
        kind
    );
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_component_value_kinds_use_declaration_order_discriminants() {
    use ComponentValueKind::*;

    let kinds = [
        Null, Bool, I64, U64, F64, String, List, Map, AssetRef, EntityRef, PackedU16, PackedU32,
        PackedI32, PackedF32, Bytes,
    ];
    for (tag, kind) in kinds.into_iter().enumerate() {
        let bytes = [u8::try_from(tag).unwrap()];
        assert_eq!(postcard::to_stdvec(&kind).unwrap(), bytes);
        assert_eq!(postcard::from_bytes(&bytes), Ok(kind));
    }
    assert!(postcard::from_bytes::<ComponentValueKind>(&[15]).is_err());
}

#[cfg(all(feature = "postcard", not(feature = "serde")))]
#[test]
fn postcard_only_component_values_and_paths_reject_human_readable_codecs() {
    use nara_reflect::ComponentFieldPathSegment;

    let value = ComponentValue::Null;
    let segment = ComponentFieldPathSegment::field("speed");
    let bytes = postcard::to_stdvec(&segment).unwrap();
    assert_eq!(postcard::from_bytes(&bytes), Ok(segment.clone()));
    for error in [
        ron::to_string(&value).unwrap_err().to_string(),
        ron::from_str::<ComponentValue>("Null")
            .unwrap_err()
            .to_string(),
    ] {
        assert!(error.contains("enable the serde feature for human-readable component values"));
    }
    for error in [
        ron::to_string(&segment).unwrap_err().to_string(),
        ron::from_str::<ComponentFieldPathSegment>(r#"Field("speed")"#)
            .unwrap_err()
            .to_string(),
    ] {
        assert!(error.contains("enable the serde feature for human-readable field paths"));
    }
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_rejects_component_values_deeper_than_64_levels() {
    let boundary = (1..64).fold(ComponentValue::Null, |value, _| {
        ComponentValue::List(vec![value])
    });
    let bytes = postcard::to_stdvec(&boundary).unwrap();
    assert_eq!(postcard::from_bytes(&bytes), Ok(boundary.clone()));

    let bytes = postcard::to_stdvec(&ComponentValue::List(vec![boundary])).unwrap();
    assert_eq!(
        postcard::from_bytes::<ComponentValue>(&bytes),
        Err(postcard::Error::SerdeDeCustom)
    );
}

#[cfg(feature = "postcard")]
#[test]
fn standalone_postcard_shares_a_node_budget_across_sibling_lists() {
    for (extra, accepted) in [(0, true), (1, false)] {
        let value = ComponentValue::List(vec![
            ComponentValue::List(vec![ComponentValue::Null; 8_190]),
            ComponentValue::List(vec![ComponentValue::Null; 8_191 + extra]),
        ]);
        let bytes = postcard::to_stdvec(&value).unwrap();
        assert_eq!(
            postcard::from_bytes::<ComponentValue>(&bytes).is_ok(),
            accepted
        );
    }
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_rejects_non_finite_scalar_and_packed_floats() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut bytes = vec![4]; // F64
        bytes.extend(value.to_le_bytes());
        assert_eq!(
            postcard::from_bytes::<ComponentValue>(&bytes),
            Err(postcard::Error::SerdeDeCustom)
        );
    }
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut bytes = vec![13, 1]; // PackedF32 with one element
        bytes.extend(value.to_le_bytes());
        assert_eq!(
            postcard::from_bytes::<ComponentValue>(&bytes),
            Err(postcard::Error::SerdeDeCustom)
        );
        assert!(postcard::to_stdvec(&ComponentValue::PackedF32(vec![value])).is_err());
    }
}

#[test]
fn serialized_component_field_paths_reject_more_than_max_segments() {
    use nara_reflect::{
        ComponentFieldPath, ComponentFieldPathSegment, MAX_COMPONENT_FIELD_PATH_SEGMENTS,
    };

    let at_limit = ComponentFieldPath::new(
        (0..MAX_COMPONENT_FIELD_PATH_SEGMENTS)
            .map(|index| ComponentFieldPathSegment::Index(index as u32)),
    );
    let over_limit = ComponentFieldPath::new(
        (0..=MAX_COMPONENT_FIELD_PATH_SEGMENTS)
            .map(|index| ComponentFieldPathSegment::Index(index as u32)),
    );

    #[cfg(feature = "serde")]
    {
        let ok_json = serde_json::to_vec(&at_limit).unwrap();
        assert_eq!(
            serde_json::from_slice::<ComponentFieldPath>(&ok_json).unwrap(),
            at_limit
        );
        let bad_json = serde_json::to_vec(&over_limit).unwrap();
        assert!(serde_json::from_slice::<ComponentFieldPath>(&bad_json).is_err());
    }

    #[cfg(feature = "postcard")]
    {
        let ok_bytes = postcard::to_stdvec(&at_limit).unwrap();
        assert_eq!(
            postcard::from_bytes::<ComponentFieldPath>(&ok_bytes).unwrap(),
            at_limit
        );
        let bad_bytes = postcard::to_stdvec(&over_limit).unwrap();
        assert!(postcard::from_bytes::<ComponentFieldPath>(&bad_bytes).is_err());
    }
}
