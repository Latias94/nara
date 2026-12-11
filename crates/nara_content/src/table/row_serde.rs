use nara_reflect::ComponentValue;
use serde::{
    Deserialize, Deserializer,
    de::{
        self, IntoDeserializer, Visitor,
        value::{BorrowedStrDeserializer, MapDeserializer, SeqDeserializer},
    },
};

use super::{DataTableError, TableFieldType, TableRowRef};

type Error = de::value::Error;

impl<'a> TableRowRef<'a> {
    /// Deserializes this row as a Serde record. String cells can name unit enum variants,
    /// including names declared with `#[serde(rename)]`. Missing cells use Serde defaults,
    /// and unknown columns follow the record's Serde policy.
    pub fn deserialize<R: Deserialize<'a>>(self) -> Result<R, DataTableError> {
        let fields = self.fields().map(|(column, value)| {
            (
                BorrowedStrDeserializer::new(&column.name),
                Cell(value, Some(column.kind)),
            )
        });
        Ok(R::deserialize(MapDeserializer::new(fields))?)
    }
}

struct Cell<'a>(&'a ComponentValue, Option<TableFieldType>);

enum PrimaryReferenceField {
    Source(String),
    Product,
}

impl<'de> IntoDeserializer<'de, Error> for PrimaryReferenceField {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> Deserializer<'de> for PrimaryReferenceField {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self {
            Self::Source(source) => visitor.visit_string(source),
            Self::Product => {
                MapDeserializer::new([("kind", "primary")].into_iter()).deserialize_any(visitor)
            }
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier ignored_any
    }
}

fn visit_record<'de, V: Visitor<'de>>(
    fields: &'de std::collections::BTreeMap<String, ComponentValue>,
    visitor: V,
) -> Result<V::Value, Error> {
    MapDeserializer::new(
        fields
            .iter()
            .map(|(name, value)| (BorrowedStrDeserializer::new(name), Cell(value, None))),
    )
    .deserialize_any(visitor)
}

macro_rules! integer_deserializers {
    ($cell:ident, $visit:ident, $($method:ident),+ $(,)?) => {
        $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            match self.0 {
                ComponentValue::$cell(value) => visitor.$visit(*value),
                _ => Err(de::Error::custom(concat!("expected table cell type ", stringify!($cell)))),
            }
        })+
    };
}

impl<'de> IntoDeserializer<'de, Error> for Cell<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> Deserializer<'de> for Cell<'de> {
    type Error = Error;

    integer_deserializers!(
        I64,
        visit_i64,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
    );
    integer_deserializers!(
        U64,
        visit_u64,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
    );

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.0 {
            ComponentValue::Null => visitor.visit_unit(),
            ComponentValue::Bool(value) => visitor.visit_bool(*value),
            ComponentValue::I64(value) => visitor.visit_i64(*value),
            ComponentValue::U64(value) => visitor.visit_u64(*value),
            ComponentValue::F64(value) => visitor.visit_f64(value.get()),
            ComponentValue::String(value) => visitor.visit_borrowed_str(value),
            ComponentValue::AssetReference(value) => visitor.visit_string(value.to_string()),
            ComponentValue::List(values) => {
                SeqDeserializer::new(values.iter().map(|value| Cell(value, None)))
                    .deserialize_any(visitor)
            }
            ComponentValue::Map(fields) => {
                let channels: &[&str] = match self.1 {
                    Some(TableFieldType::Vec2) => &["x", "y"],
                    Some(TableFieldType::Vec3) => &["x", "y", "z"],
                    Some(TableFieldType::Vec4) => &["x", "y", "z", "w"],
                    Some(TableFieldType::Color) => &["r", "g", "b", "a"],
                    Some(TableFieldType::AssetRef) => {
                        let Some(ComponentValue::Map(reference)) = fields.get("value") else {
                            return Err(de::Error::custom(
                                "expected a table asset product reference",
                            ));
                        };
                        return visit_record(reference, visitor);
                    }
                    _ => return visit_record(fields, visitor),
                };
                SeqDeserializer::new(channels.iter().map(|name| Cell(&fields[*name], None)))
                    .deserialize_any(visitor)
            }
            _ => Err(de::Error::custom("unsupported table cell type")),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.0 {
            ComponentValue::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.0 {
            ComponentValue::String(value) => {
                visitor.visit_enum(BorrowedStrDeserializer::new(value))
            }
            _ => Err(de::Error::custom(
                "expected a string naming a unit enum variant",
            )),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let ComponentValue::F64(value) = self.0 else {
            return Err(de::Error::custom("expected a floating-point table cell"));
        };
        let value = value.get() as f32;
        if !value.is_finite() {
            return Err(de::Error::custom("table float is outside the f32 range"));
        }
        visitor.visit_f32(value)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.0 {
            ComponentValue::F64(value) => visitor.visit_f64(value.get()),
            _ => Err(de::Error::custom("expected a floating-point table cell")),
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        if name == "AssetProductRef"
            && let ComponentValue::AssetReference(source) = self.0
        {
            // The primary reference shares its stored cell representation with AssetId.
            // Keep the UUID string for AssetId's scalar deserializer.
            let entries = [
                ("source", PrimaryReferenceField::Source(source.to_string())),
                ("product", PrimaryReferenceField::Product),
            ];
            return MapDeserializer::new(entries.into_iter()).deserialize_any(visitor);
        }
        self.deserialize_any(visitor)
    }

    serde::forward_to_deserialize_any! {
        bool char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map
        identifier ignored_any
    }
}
