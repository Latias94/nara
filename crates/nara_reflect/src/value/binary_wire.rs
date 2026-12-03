//! Postcard representation of dynamic component values.

use std::{collections::BTreeMap, fmt};

use nara_core::{AssetId, EntityUuid};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor},
};
use uuid::Uuid;

use super::{ComponentFloat, ComponentValue};

const MAX_DEPTH: u8 = 64;

#[derive(Serialize)]
enum BinaryValue<'a> {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(ComponentFloat),
    String(&'a str),
    List(&'a [ComponentValue]),
    Map(&'a BTreeMap<String, ComponentValue>),
    AssetReference([u8; 16]),
    EntityReference([u8; 16]),
    PackedU16(&'a [u16]),
    PackedU32(&'a [u32]),
    PackedI32(&'a [i32]),
    PackedF32(&'a [f32]),
    Bytes(&'a [u8]),
}

#[derive(Deserialize)]
#[serde(variant_identifier)]
enum Tag {
    Null,
    Bool,
    I64,
    U64,
    F64,
    String,
    List,
    Map,
    AssetReference,
    EntityReference,
    PackedU16,
    PackedU32,
    PackedI32,
    PackedF32,
    Bytes,
}

pub(super) fn serialize<S: Serializer>(
    value: &ComponentValue,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let binary = match value {
        ComponentValue::Null => BinaryValue::Null,
        ComponentValue::Bool(value) => BinaryValue::Bool(*value),
        ComponentValue::I64(value) => BinaryValue::I64(*value),
        ComponentValue::U64(value) => BinaryValue::U64(*value),
        ComponentValue::F64(value) => BinaryValue::F64(*value),
        ComponentValue::String(value) => BinaryValue::String(value),
        ComponentValue::List(value) => BinaryValue::List(value),
        ComponentValue::Map(value) => BinaryValue::Map(value),
        ComponentValue::AssetReference(value) => {
            BinaryValue::AssetReference(value.as_uuid().into_bytes())
        }
        ComponentValue::EntityReference(value) => {
            BinaryValue::EntityReference(value.as_uuid().into_bytes())
        }
        ComponentValue::PackedU16(value) => BinaryValue::PackedU16(value),
        ComponentValue::PackedU32(value) => BinaryValue::PackedU32(value),
        ComponentValue::PackedI32(value) => BinaryValue::PackedI32(value),
        ComponentValue::PackedF32(value) => {
            if value.iter().any(|value| !value.is_finite()) {
                return Err(serde::ser::Error::custom(
                    "packed float requires finite f32 values",
                ));
            }
            BinaryValue::PackedF32(value)
        }
        ComponentValue::Bytes(value) => BinaryValue::Bytes(value),
    };
    binary.serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ComponentValue, D::Error> {
    ValueSeed(MAX_DEPTH).deserialize(deserializer)
}

#[derive(Clone, Copy)]
struct ValueSeed(u8);

impl<'de> DeserializeSeed<'de> for ValueSeed {
    type Value = ComponentValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if self.0 == 0 {
            return Err(de::Error::custom("component value exceeds maximum depth"));
        }
        deserializer.deserialize_enum("BinaryValue", &[], self)
    }
}

impl<'de> Visitor<'de> for ValueSeed {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a binary component value")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        let (tag, payload) = data.variant::<Tag>()?;
        match tag {
            Tag::Null => {
                payload.unit_variant()?;
                Ok(ComponentValue::Null)
            }
            Tag::Bool => payload.newtype_variant().map(ComponentValue::Bool),
            Tag::I64 => payload.newtype_variant().map(ComponentValue::I64),
            Tag::U64 => payload.newtype_variant().map(ComponentValue::U64),
            Tag::F64 => payload.newtype_variant().map(ComponentValue::F64),
            Tag::String => payload.newtype_variant().map(ComponentValue::String),
            Tag::List | Tag::Map => payload.newtype_variant_seed(CollectionSeed {
                tag,
                item: ValueSeed(self.0 - 1),
            }),
            Tag::AssetReference => {
                AssetId::try_from_uuid(Uuid::from_bytes(payload.newtype_variant()?))
                    .map(ComponentValue::AssetReference)
                    .map_err(de::Error::custom)
            }
            Tag::EntityReference => {
                EntityUuid::try_from_uuid(Uuid::from_bytes(payload.newtype_variant()?))
                    .map(ComponentValue::EntityReference)
                    .map_err(de::Error::custom)
            }
            Tag::PackedU16 => payload.newtype_variant().map(ComponentValue::PackedU16),
            Tag::PackedU32 => payload.newtype_variant().map(ComponentValue::PackedU32),
            Tag::PackedI32 => payload.newtype_variant().map(ComponentValue::PackedI32),
            Tag::PackedF32 => {
                let values: Vec<f32> = payload.newtype_variant()?;
                if values.iter().any(|value| !value.is_finite()) {
                    return Err(de::Error::custom("packed float requires finite f32 values"));
                }
                Ok(ComponentValue::PackedF32(values))
            }
            Tag::Bytes => payload.newtype_variant().map(ComponentValue::Bytes),
        }
    }
}

struct CollectionSeed {
    tag: Tag,
    item: ValueSeed,
}

impl<'de> DeserializeSeed<'de> for CollectionSeed {
    type Value = ComponentValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        match self.tag {
            Tag::List => deserializer.deserialize_seq(self),
            _ => deserializer.deserialize_map(self),
        }
    }
}

impl<'de> Visitor<'de> for CollectionSeed {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a list or map of binary component values")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(self.item)? {
            values.push(value);
        }
        Ok(ComponentValue::List(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            if values
                .insert(key, map.next_value_seed(self.item)?)
                .is_some()
            {
                return Err(de::Error::custom("duplicate component value map key"));
            }
        }
        Ok(ComponentValue::Map(values))
    }
}
