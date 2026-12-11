use nara_reflect::ComponentValue;
use serde::{
    Deserialize, Deserializer,
    de::{
        self, IntoDeserializer, Visitor,
        value::{BorrowedStrDeserializer, MapDeserializer, SeqDeserializer},
    },
};

use super::{DataTableError, TableRowRef};

type Error = de::value::Error;

impl<'a> TableRowRef<'a> {
    /// Deserializes this row as a Serde record. String cells can name unit enum variants,
    /// including names declared with `#[serde(rename)]`. Missing cells use Serde defaults,
    /// and unknown columns follow the record's Serde policy.
    pub fn deserialize<R: Deserialize<'a>>(self) -> Result<R, DataTableError> {
        let fields = self
            .fields()
            .map(|(name, value)| (BorrowedStrDeserializer::new(name), Cell(value)));
        Ok(R::deserialize(MapDeserializer::new(fields))?)
    }
}

struct Cell<'a>(&'a ComponentValue);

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
                SeqDeserializer::new(values.iter().map(Cell)).deserialize_any(visitor)
            }
            ComponentValue::Map(fields) => MapDeserializer::new(
                fields
                    .iter()
                    .map(|(name, value)| (BorrowedStrDeserializer::new(name), Cell(value))),
            )
            .deserialize_any(visitor),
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

    serde::forward_to_deserialize_any! {
        bool char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}
