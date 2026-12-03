//! String discriminants remain intact when a containing format buffers a value before its tag.

mod packed;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
};

use serde::{
    Deserialize, Deserializer, Serializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    ser::SerializeStruct,
};

use super::{
    ComponentFloat, ComponentValue,
    decode::{ComponentValueDecodeBudget, TextSeed},
};
use packed::{Number, PackedBuffer, PackedKind};

enum Payload {
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Float(ComponentFloat),
    Text(String),
    List(Vec<ComponentValue>),
    Numbers(PackedBuffer),
    EmptySeq,
    Map(BTreeMap<String, ComponentValue>),
    Unit,
}

enum Field {
    Type,
    Value,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(FieldVisitor)
    }
}

struct FieldVisitor;

impl<'de> Visitor<'de> for FieldVisitor {
    type Value = Field;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a component value field")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        match value {
            "type" => Ok(Field::Type),
            "value" => Ok(Field::Value),
            _ => Err(E::unknown_field(value, &["type", "value"])),
        }
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        match value {
            0 => Ok(Field::Type),
            1 => Ok(Field::Value),
            _ => Err(E::invalid_value(de::Unexpected::Unsigned(value), &self)),
        }
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        match std::str::from_utf8(value) {
            Ok(value) => self.visit_str(value),
            Err(_) => Err(E::invalid_value(de::Unexpected::Bytes(value), &self)),
        }
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ComponentValue, D::Error> {
    deserialize_bounded(
        deserializer,
        0,
        &mut ComponentValueDecodeBudget::unbounded(),
    )
}

pub(super) fn deserialize_bounded<'de, D: Deserializer<'de>>(
    deserializer: D,
    depth: usize,
    budget: &mut ComponentValueDecodeBudget,
) -> Result<ComponentValue, D::Error> {
    budget.begin_node(depth, 0)?;
    deserializer.deserialize_struct("ValueWire", &["type", "value"], ValueSeed { depth, budget })
}

struct ValueSeed<'a> {
    depth: usize,
    budget: &'a mut ComponentValueDecodeBudget,
}

impl ValueSeed<'_> {
    fn reborrow(&mut self) -> ValueSeed<'_> {
        ValueSeed {
            depth: self.depth,
            budget: self.budget,
        }
    }

    fn child(&mut self) -> ValueSeed<'_> {
        ValueSeed {
            depth: self.depth + 1,
            budget: self.budget,
        }
    }
}

impl<'de> DeserializeSeed<'de> for ValueSeed<'_> {
    type Value = ComponentValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.budget.begin_node(self.depth, 0)?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ValueSeed<'_> {
    type Value = ComponentValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("struct ValueWire")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut kind = None;
        let mut value = None;
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Type => {
                    if kind.is_some() {
                        return Err(de::Error::duplicate_field("type"));
                    }
                    kind = Some(map.next_value_seed(TextSeed::Tag)?);
                }
                Field::Value => {
                    if value.is_some() {
                        return Err(de::Error::duplicate_field("value"));
                    }
                    value = Some(map.next_value_seed(PayloadSeed {
                        kind: kind.as_deref(),
                        node: self.reborrow(),
                    })?);
                }
            }
        }
        decode_value(
            kind.as_deref()
                .ok_or_else(|| de::Error::missing_field("type"))?,
            value,
            self.budget,
        )
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let kind = sequence
            .next_element_seed(TextSeed::Tag)?
            .ok_or_else(|| de::Error::invalid_length(0, &self))?;
        let value = sequence.next_element_seed(PayloadSeed {
            kind: Some(&kind),
            node: self.reborrow(),
        })?;
        if value.is_some() && sequence.next_element::<de::IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(
                3,
                &"at most two component value elements",
            ));
        }
        decode_value(&kind, value, self.budget)
    }
}

fn decode_value<E: de::Error>(
    kind: &str,
    value: Option<Payload>,
    budget: &mut ComponentValueDecodeBudget,
) -> Result<ComponentValue, E> {
    let decoded = match (kind, value) {
        ("null", None | Some(Payload::Unit)) => Ok(ComponentValue::Null),
        ("bool", Some(Payload::Bool(value))) => Ok(ComponentValue::Bool(value)),
        ("i64", Some(Payload::Signed(value))) => Ok(ComponentValue::I64(value)),
        ("i64", Some(Payload::Unsigned(value))) => i64::try_from(value)
            .map(ComponentValue::I64)
            .map_err(serde::de::Error::custom),
        ("u64", Some(Payload::Unsigned(value))) => Ok(ComponentValue::U64(value)),
        ("u64", Some(Payload::Signed(value))) => u64::try_from(value)
            .map(ComponentValue::U64)
            .map_err(serde::de::Error::custom),
        ("f64", Some(Payload::Float(value))) => Ok(ComponentValue::F64(value)),
        ("f64", Some(Payload::Signed(value))) => ComponentFloat::new(value as f64)
            .map(ComponentValue::F64)
            .map_err(serde::de::Error::custom),
        ("f64", Some(Payload::Unsigned(value))) => ComponentFloat::new(value as f64)
            .map(ComponentValue::F64)
            .map_err(serde::de::Error::custom),
        ("string", Some(Payload::Text(value))) => Ok(ComponentValue::String(value)),
        ("list", Some(Payload::List(value))) => return Ok(ComponentValue::List(value)),
        ("list", Some(Payload::EmptySeq)) => {
            budget.add_bytes(8)?;
            return Ok(ComponentValue::List(Vec::new()));
        }
        ("map", Some(Payload::Map(value))) => return Ok(ComponentValue::Map(value)),
        ("asset_ref", Some(Payload::Text(value))) => value
            .parse()
            .map(ComponentValue::AssetReference)
            .map_err(de::Error::custom),
        ("entity_ref", Some(Payload::Text(value))) => value
            .parse()
            .map(ComponentValue::EntityReference)
            .map_err(de::Error::custom),
        (tag, Some(Payload::Numbers(values))) if let Some(kind) = PackedKind::from_tag(tag) => {
            return values.finish(kind, budget);
        }
        (tag, Some(Payload::EmptySeq)) if let Some(kind) = PackedKind::from_tag(tag) => {
            return Ok(kind.empty_value());
        }
        _ => Err(serde::de::Error::custom(
            "component value payload does not match its type",
        )),
    }?;
    budget.add_bytes(match &decoded {
        ComponentValue::String(value) => value.len(),
        ComponentValue::AssetReference(_) | ComponentValue::EntityReference(_) => 16,
        _ => 8,
    })?;
    Ok(decoded)
}

struct PayloadSeed<'a> {
    kind: Option<&'a str>,
    node: ValueSeed<'a>,
}

impl<'de> DeserializeSeed<'de> for PayloadSeed<'_> {
    type Value = Payload;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        match self.kind {
            Some("packed_u16" | "packed_u32" | "packed_i32" | "packed_f32" | "bytes") => {
                deserializer.deserialize_seq(self)
            }
            _ => deserializer.deserialize_any(self),
        }
    }
}

impl<'de> Visitor<'de> for PayloadSeed<'_> {
    type Value = Payload;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a component value payload")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Payload::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Payload::Signed(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(i64::try_from(value).map_or(Payload::Unsigned(value), Payload::Signed))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        ComponentFloat::new(value)
            .map(Payload::Float)
            .map_err(E::custom)
    }

    fn visit_char<E: de::Error>(self, value: char) -> Result<Self::Value, E> {
        Err(E::invalid_type(de::Unexpected::Char(value), &self))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        self.check_text(value.len())?;
        Ok(Payload::Text(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        self.check_text(value.len())?;
        Ok(Payload::Text(value))
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        self.visit_str(std::str::from_utf8(value).map_err(E::custom)?)
    }

    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        self.visit_string(String::from_utf8(value).map_err(E::custom)?)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Payload::Unit)
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut sequence: A) -> Result<Self::Value, A::Error> {
        if let Some(kind) = self.kind.and_then(PackedKind::from_tag) {
            return PackedBuffer::read(sequence, Some(kind), None, self.node.budget)
                .map(Payload::Numbers);
        }
        if self.kind == Some("list") {
            self.node.budget.add_bytes(8)?;
            self.node.budget.check_children(sequence.size_hint())?;
            return read_list(sequence, &mut self.node, Vec::new());
        }
        if self.kind.is_some() {
            return Err(de::Error::invalid_type(de::Unexpected::Seq, &self));
        }
        let length = sequence.size_hint();
        match sequence.next_element_seed(FirstItemSeed {
            node: self.node.reborrow(),
            length,
        })? {
            Some(FirstItem::Value(value)) => read_list(sequence, &mut self.node, vec![value]),
            Some(FirstItem::Number(number)) => {
                PackedBuffer::read(sequence, None, Some(number), self.node.budget)
                    .map(Payload::Numbers)
            }
            None => Ok(Payload::EmptySeq),
        }
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.kind.is_some_and(|kind| kind != "map") {
            return Err(de::Error::invalid_type(de::Unexpected::Map, &self));
        }
        self.node.budget.add_bytes(8)?;
        self.node.budget.check_children(map.size_hint())?;
        let mut values = BTreeMap::new();
        while let Some(key) = map.next_key_seed(self.node.budget.key_seed())? {
            match values.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(map.next_value_seed(self.node.child())?);
                }
                Entry::Occupied(entry) => {
                    return Err(de::Error::custom(format_args!(
                        "duplicate component value map key {:?}",
                        entry.key()
                    )));
                }
            }
        }
        Ok(Payload::Map(values))
    }
}

impl PayloadSeed<'_> {
    fn check_text<E: de::Error>(&self, len: usize) -> Result<(), E> {
        if matches!(self.kind, Some("asset_ref" | "entity_ref")) {
            if len > 45 {
                return Err(E::custom("expected a UUID"));
            }
        } else if self.kind.is_some() || len > 45 {
            self.node.budget.check_bytes(len)?;
        }
        Ok(())
    }
}

fn read_list<'de, A: SeqAccess<'de>>(
    mut sequence: A,
    node: &mut ValueSeed<'_>,
    mut values: Vec<ComponentValue>,
) -> Result<Payload, A::Error> {
    while let Some(value) = sequence.next_element_seed(node.child())? {
        values.push(value);
    }
    Ok(Payload::List(values))
}

enum FirstItem {
    Number(Number),
    Value(ComponentValue),
}

struct FirstItemSeed<'a> {
    node: ValueSeed<'a>,
    length: Option<usize>,
}

impl<'a> FirstItemSeed<'a> {
    fn begin_list<E: de::Error>(self) -> Result<ValueSeed<'a>, E> {
        self.node.budget.add_bytes(8)?;
        self.node.budget.check_children(self.length)?;
        let ValueSeed { depth, budget } = self.node;
        budget.begin_node(depth + 1, 0)?;
        Ok(ValueSeed {
            depth: depth + 1,
            budget,
        })
    }
}

impl<'de> DeserializeSeed<'de> for FirstItemSeed<'_> {
    type Value = FirstItem;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for FirstItemSeed<'_> {
    type Value = FirstItem;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a component value or a packed number")
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(FirstItem::Number(Number::Integer(value)))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(FirstItem::Number(Number::from_unsigned(value)))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(FirstItem::Number(Number::Float(value)))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.begin_list()?.visit_map(map).map(FirstItem::Value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, sequence: A) -> Result<Self::Value, A::Error> {
        self.begin_list()?.visit_seq(sequence).map(FirstItem::Value)
    }
}

pub(super) fn serialize<S: Serializer>(
    value: &ComponentValue,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use ComponentValue as Value;

    let tag = match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::I64(_) => "i64",
        Value::U64(_) => "u64",
        Value::F64(_) => "f64",
        Value::String(_) => "string",
        Value::List(_) => "list",
        Value::Map(_) => "map",
        Value::AssetReference(_) => "asset_ref",
        Value::EntityReference(_) => "entity_ref",
        Value::PackedU16(_) => "packed_u16",
        Value::PackedU32(_) => "packed_u32",
        Value::PackedI32(_) => "packed_i32",
        Value::PackedF32(_) => "packed_f32",
        Value::Bytes(_) => "bytes",
    };
    let mut wire = serializer.serialize_struct(
        "ComponentValue",
        if matches!(value, Value::Null) { 1 } else { 2 },
    )?;
    wire.serialize_field("type", tag)?;
    match value {
        Value::Null => {}
        Value::Bool(value) => wire.serialize_field("value", value)?,
        Value::I64(value) => wire.serialize_field("value", value)?,
        Value::U64(value) => wire.serialize_field("value", value)?,
        Value::F64(value) => wire.serialize_field("value", value)?,
        Value::String(value) => wire.serialize_field("value", value)?,
        Value::List(value) => wire.serialize_field("value", value)?,
        Value::Map(value) => wire.serialize_field("value", value)?,
        Value::AssetReference(value) => wire.serialize_field("value", &value.to_string())?,
        Value::EntityReference(value) => wire.serialize_field("value", &value.to_string())?,
        Value::PackedU16(value) => wire.serialize_field("value", value)?,
        Value::PackedU32(value) => wire.serialize_field("value", value)?,
        Value::PackedI32(value) => wire.serialize_field("value", value)?,
        Value::PackedF32(value) => {
            if value.iter().any(|value| !value.is_finite()) {
                return Err(serde::ser::Error::custom(
                    "packed float requires finite f32 values",
                ));
            }
            wire.serialize_field("value", value)?;
        }
        Value::Bytes(value) => wire.serialize_field("value", value)?,
    }
    wire.end()
}
