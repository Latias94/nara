//! Postcard representation of dynamic component values.

use std::{collections::BTreeMap, fmt, mem::size_of};

use nara_core::source::AssetProductRef;
use nara_core::{AssetId, EntityUuid};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor},
};
use uuid::Uuid;

use crate::{
    ComponentCodecError,
    binary::{PostcardElementBudget, PostcardField, PostcardReference},
    schema::validate_dynamic_map,
};

use super::{
    ComponentFloat, ComponentValue,
    decode::{ComponentValueDecodeBudget, TextSeed},
};

const GENERIC_DEPTH_LIMIT: usize = 64;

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
    ValueSeed {
        depth: 0,
        elements: None,
        budget: &mut ComponentValueDecodeBudget::unbounded(),
        native: false,
        map_root: false,
    }
    .deserialize(deserializer)
}

pub(super) fn deserialize_bounded<'de, D: Deserializer<'de>>(
    deserializer: D,
    depth: usize,
    budget: &mut ComponentValueDecodeBudget,
) -> Result<ComponentValue, D::Error> {
    ValueSeed {
        depth,
        elements: None,
        budget,
        native: false,
        map_root: false,
    }
    .deserialize(deserializer)
}

impl PostcardField for BTreeMap<String, ComponentValue> {
    const HAS_REFERENCES: bool = true;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        validate_dynamic_map(self, depth).map_err(serde::ser::Error::custom)?;
        reserve_dynamic_elements(self.values(), budget).map_err(serde::ser::Error::custom)?;
        BinaryValue::Map(self).serialize(serializer)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let seed = ValueSeed {
            depth,
            elements: Some(budget),
            budget: &mut ComponentValueDecodeBudget::default(),
            native: true,
            map_root: true,
        };
        let ComponentValue::Map(values) = seed.deserialize(deserializer)? else {
            return Err(de::Error::custom("expected a dynamic map"));
        };
        Ok(values)
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        let mut pending: Vec<_> = self.values().rev().collect();
        while let Some(value) = pending.pop() {
            match value {
                ComponentValue::AssetReference(id) => {
                    visit(PostcardReference::immediate_asset(
                        AssetProductRef::primary(*id),
                    ));
                }
                ComponentValue::EntityReference(id) => visit(PostcardReference::Entity(*id)),
                ComponentValue::List(values) => pending.extend(values.iter().rev()),
                ComponentValue::Map(values) => pending.extend(values.values().rev()),
                _ => {}
            }
        }
        Ok(())
    }
}

fn reserve_dynamic_elements<'a>(
    values: impl Iterator<Item = &'a ComponentValue>,
    budget: &mut PostcardElementBudget,
) -> Result<(), crate::binary::ElementBudgetExceeded> {
    for value in values {
        budget.reserve(1)?;
        match value {
            ComponentValue::List(values) => reserve_dynamic_elements(values.iter(), budget)?,
            ComponentValue::Map(values) => reserve_dynamic_elements(values.values(), budget)?,
            _ => {}
        }
    }
    Ok(())
}

struct ValueSeed<'a> {
    depth: usize,
    elements: Option<&'a mut PostcardElementBudget>,
    budget: &'a mut ComponentValueDecodeBudget,
    native: bool,
    map_root: bool,
}

impl ValueSeed<'_> {
    fn child(&mut self) -> ValueSeed<'_> {
        ValueSeed {
            depth: self.depth + 1,
            elements: self.elements.as_deref_mut(),
            budget: self.budget,
            native: self.native,
            map_root: false,
        }
    }
}

impl<'de> DeserializeSeed<'de> for ValueSeed<'_> {
    type Value = ComponentValue;

    fn deserialize<D: Deserializer<'de>>(
        mut self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        if !self.map_root
            && let Some(budget) = &mut self.elements
        {
            budget.reserve(1).map_err(de::Error::custom)?;
        }
        if !self.native && self.depth >= GENERIC_DEPTH_LIMIT {
            return Err(de::Error::custom("component value exceeds maximum depth"));
        }
        self.budget.begin_node(self.depth, 0)?;
        deserializer.deserialize_enum("BinaryValue", &[], self)
    }
}

impl<'de> Visitor<'de> for ValueSeed<'_> {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a binary component value")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        let (tag, payload) = data.variant::<Tag>()?;
        if self.map_root && !matches!(tag, Tag::Map) {
            return Err(de::Error::custom("expected a dynamic map"));
        }
        let bytes = match tag {
            Tag::String
            | Tag::PackedU16
            | Tag::PackedU32
            | Tag::PackedI32
            | Tag::PackedF32
            | Tag::Bytes => 0,
            Tag::AssetReference | Tag::EntityReference => 16,
            _ => 8,
        };
        self.budget.add_bytes(bytes)?;
        match tag {
            Tag::Null => {
                payload.unit_variant()?;
                Ok(ComponentValue::Null)
            }
            Tag::Bool => payload.newtype_variant().map(ComponentValue::Bool),
            Tag::I64 => payload.newtype_variant().map(ComponentValue::I64),
            Tag::U64 => payload.newtype_variant().map(ComponentValue::U64),
            Tag::F64 => payload.newtype_variant().map(ComponentValue::F64),
            Tag::String => payload
                .newtype_variant_seed(TextSeed::String(self.budget))
                .map(ComponentValue::String),
            Tag::List | Tag::Map => payload.newtype_variant_seed(CollectionSeed {
                list: matches!(tag, Tag::List),
                node: self,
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
            Tag::PackedU16 => payload
                .newtype_variant_seed(PackedSeed(self.budget, |_| true))
                .map(ComponentValue::PackedU16),
            Tag::PackedU32 => payload
                .newtype_variant_seed(PackedSeed(self.budget, |_| true))
                .map(ComponentValue::PackedU32),
            Tag::PackedI32 => payload
                .newtype_variant_seed(PackedSeed(self.budget, |_| true))
                .map(ComponentValue::PackedI32),
            Tag::PackedF32 => payload
                .newtype_variant_seed(PackedSeed(self.budget, |value: &f32| value.is_finite()))
                .map(ComponentValue::PackedF32),
            Tag::Bytes => payload
                .newtype_variant_seed(PackedSeed(self.budget, |_| true))
                .map(ComponentValue::Bytes),
        }
    }
}

struct CollectionSeed<'a> {
    list: bool,
    node: ValueSeed<'a>,
}

impl<'de> DeserializeSeed<'de> for CollectionSeed<'_> {
    type Value = ComponentValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if self.list {
            deserializer.deserialize_seq(self)
        } else {
            deserializer.deserialize_map(self)
        }
    }
}

impl<'de> Visitor<'de> for CollectionSeed<'_> {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a list or map of binary component values")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut sequence: A) -> Result<Self::Value, A::Error> {
        self.node.budget.check_children(sequence.size_hint())?;
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(self.node.child())? {
            values.push(value);
        }
        Ok(ComponentValue::List(values))
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        self.node.budget.check_children(map.size_hint())?;
        let mut values = BTreeMap::new();
        while let Some(key) = map.next_key_seed(self.node.budget.key_seed())? {
            if self.node.native
                && values
                    .last_key_value()
                    .is_some_and(|(previous, _)| previous >= &key)
            {
                return Err(de::Error::custom(
                    "unordered or duplicate component value map key",
                ));
            }
            if values.contains_key(&key) {
                return Err(de::Error::custom("duplicate component value map key"));
            }
            values.insert(key, map.next_value_seed(self.node.child())?);
        }
        Ok(ComponentValue::Map(values))
    }
}

struct PackedSeed<'a, T>(&'a mut ComponentValueDecodeBudget, fn(&T) -> bool);

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for PackedSeed<'_, T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for PackedSeed<'_, T> {
    type Value = Vec<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a packed numeric sequence")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
        if let Some(count) = source.size_hint() {
            self.0.check_bytes(count.saturating_mul(size_of::<T>()))?;
        }
        let mut values = Vec::new();
        while let Some(value) = source.next_element::<T>()? {
            self.0.add_bytes(size_of::<T>())?;
            if !(self.1)(&value) {
                return Err(de::Error::custom("packed float requires finite f32 values"));
            }
            values.push(value);
        }
        Ok(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AdvertisedLength(usize);

    impl<'de> SeqAccess<'de> for AdvertisedLength {
        type Error = de::value::Error;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            _seed: T,
        ) -> Result<Option<T::Value>, Self::Error> {
            panic!("the advertised length must fail before reading elements")
        }

        fn size_hint(&self) -> Option<usize> {
            Some(self.0)
        }
    }

    #[test]
    fn native_collections_check_advertised_lengths_before_reading_elements() {
        let mut budget = ComponentValueDecodeBudget::default();
        budget.begin_node::<de::value::Error>(0, 8).unwrap();
        let list = CollectionSeed {
            list: true,
            node: ValueSeed {
                depth: 0,
                elements: None,
                budget: &mut budget,
                native: true,
                map_root: false,
            },
        };
        let error = list.visit_seq(AdvertisedLength(16_384)).unwrap_err();
        assert!(error.to_string().contains("NodeLimit"), "{error}");

        let packed = PackedSeed::<u32>(&mut budget, |_| true);
        let error = packed.visit_seq(AdvertisedLength(1_048_576)).unwrap_err();
        assert!(error.to_string().contains("ByteLimit"), "{error}");
    }
}
