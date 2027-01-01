use nara_reflect::{ComponentValue, ComponentValueKind};

#[test]
fn runtime_primitive_lists_round_trip_within_the_byte_budget() {
    let value = ComponentValue::List((0..17_000).map(ComponentValue::U64).collect());
    assert!(value.validate().is_err());
    #[cfg(feature = "postcard")]
    assert_eq!(
        postcard::from_bytes(&postcard::to_stdvec(&value).unwrap()),
        Ok(value.clone())
    );
    #[cfg(feature = "serde")]
    {
        assert_eq!(
            serde_json::from_slice::<ComponentValue>(&serde_json::to_vec(&value).unwrap()).unwrap(),
            value
        );
        assert_eq!(
            ron::from_str::<ComponentValue>(&ron::to_string(&value).unwrap()).unwrap(),
            value
        );
    }
}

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
fn primitive_sequences_cannot_expand_beyond_the_wire_budget() {
    let bytes = 4 * 1024 * 1024;
    let slots = bytes / size_of::<ComponentValue>() + 1;
    let packed = bytes / size_of::<u32>() + 1;
    for (tag, count, value) in [
        (
            6,
            slots,
            ComponentValue::List(vec![ComponentValue::U64(0); slots]),
        ),
        (11, packed, ComponentValue::PackedU32(vec![0; packed])),
    ] {
        assert!(postcard::to_stdvec(&value).is_err());
        // Supply all elements so the decoder cannot reject a truncated frame first.
        let mut wire = vec![tag];
        wire.extend(postcard::to_stdvec(&count).unwrap());
        if tag == 6 {
            wire.extend(std::iter::repeat_n([3, 0], count).flatten()); // U64(0)
        } else {
            wire.resize(wire.len() + count, 0);
        }
        assert_eq!(
            postcard::from_bytes::<ComponentValue>(&wire),
            Err(postcard::Error::SerdeDeCustom)
        );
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

#[test]
fn sequence_patch_phases_reject_forwarded_maps() {
    use nara_reflect::KeyedListPatch;
    use serde::{
        Deserialize,
        de::value::{Error, MapAccessDeserializer, MapDeserializer},
    };

    for phase in ["remove", "insert", "reorder"] {
        // MapAccessDeserializer forwards even deserialize_seq to visit_map.
        let groups = MapDeserializer::<_, Error>::new(std::iter::empty::<(&str, &str)>());
        let fields = [(phase, MapAccessDeserializer::new(groups))];
        let de = MapDeserializer::<_, Error>::new(fields.into_iter());
        let error = KeyedListPatch::deserialize(de).unwrap_err();
        assert!(
            error.to_string().contains("invalid type: map"),
            "{phase}: {error}"
        );
    }
}

#[cfg(feature = "serde")]
mod binary_map {
    use nara_reflect::{ComponentPropertyKey, KeyedListPatch};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Visitor};
    use serde_json::{Error, Value, value::Serializer as ValueSerializer};

    // Use an in-memory map for struct fields, with binary format hints at the root.
    struct BinaryMap;

    macro_rules! delegate {
        ($($method:ident $(<$t:ident>)? ($($arg:ident: $ty:ty),*) -> $output:ident;)*) => {$(
            fn $method $(<$t: Serialize + ?Sized>)? (self, $($arg: $ty),*) -> Result<Self::$output, Error> {
                ValueSerializer.$method($($arg),*)
            }
        )*};
    }

    impl Serializer for BinaryMap {
        type Ok = Value;
        type Error = Error;
        type SerializeSeq = <ValueSerializer as Serializer>::SerializeSeq;
        type SerializeTuple = <ValueSerializer as Serializer>::SerializeTuple;
        type SerializeTupleStruct = <ValueSerializer as Serializer>::SerializeTupleStruct;
        type SerializeTupleVariant = <ValueSerializer as Serializer>::SerializeTupleVariant;
        type SerializeMap = <ValueSerializer as Serializer>::SerializeMap;
        type SerializeStruct = <ValueSerializer as Serializer>::SerializeStruct;
        type SerializeStructVariant = <ValueSerializer as Serializer>::SerializeStructVariant;

        fn is_human_readable(&self) -> bool {
            false
        }

        delegate! {
            serialize_bool(v: bool) -> Ok;
            serialize_i8(v: i8) -> Ok;
            serialize_i16(v: i16) -> Ok;
            serialize_i32(v: i32) -> Ok;
            serialize_i64(v: i64) -> Ok;
            serialize_u8(v: u8) -> Ok;
            serialize_u16(v: u16) -> Ok;
            serialize_u32(v: u32) -> Ok;
            serialize_u64(v: u64) -> Ok;
            serialize_f32(v: f32) -> Ok;
            serialize_f64(v: f64) -> Ok;
            serialize_char(v: char) -> Ok;
            serialize_str(v: &str) -> Ok;
            serialize_bytes(v: &[u8]) -> Ok;
            serialize_none() -> Ok;
            serialize_some<T>(v: &T) -> Ok;
            serialize_unit() -> Ok;
            serialize_unit_struct(name: &'static str) -> Ok;
            serialize_unit_variant(name: &'static str, index: u32, variant: &'static str) -> Ok;
            serialize_newtype_struct<T>(name: &'static str, v: &T) -> Ok;
            serialize_newtype_variant<T>(name: &'static str, index: u32, variant: &'static str, v: &T) -> Ok;
            serialize_seq(len: Option<usize>) -> SerializeSeq;
            serialize_tuple(len: usize) -> SerializeTuple;
            serialize_tuple_struct(name: &'static str, len: usize) -> SerializeTupleStruct;
            serialize_tuple_variant(name: &'static str, index: u32, variant: &'static str, len: usize) -> SerializeTupleVariant;
            serialize_map(len: Option<usize>) -> SerializeMap;
            serialize_struct(name: &'static str, len: usize) -> SerializeStruct;
            serialize_struct_variant(name: &'static str, index: u32, variant: &'static str, len: usize) -> SerializeStructVariant;
        }
    }

    struct BinaryMapReader(Value);

    impl<'de> Deserializer<'de> for BinaryMapReader {
        type Error = Error;

        fn is_human_readable(&self) -> bool {
            false
        }

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            self.0.deserialize_any(visitor)
        }

        fn deserialize_tuple<V: Visitor<'de>>(
            self,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Error> {
            self.0.deserialize_tuple(len, visitor)
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
            option unit unit_struct newtype_struct seq tuple_struct map struct enum identifier ignored_any
        }
    }

    #[test]
    fn binary_map_patch_round_trips_named_phases() {
        let mut patch = KeyedListPatch::default();
        patch.remove.insert(ComponentPropertyKey::U64(7));
        let map = patch.serialize(BinaryMap).unwrap();
        assert_eq!(map.as_object().unwrap().len(), 4);
        assert_eq!(
            KeyedListPatch::deserialize(BinaryMapReader(map)).unwrap(),
            patch
        );
        let json = serde_json::to_string(&patch).unwrap();
        assert_eq!(
            serde_json::from_str::<KeyedListPatch>(&json).unwrap(),
            patch
        );
    }
}
