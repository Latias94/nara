use std::fmt;

use serde::{
    Deserializer,
    de::{self, DeserializeSeed, SeqAccess, Visitor},
};

use super::{ComponentValue, ComponentValueDecodeBudget};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PackedKind {
    Bytes,
    U16,
    U32,
    I32,
    F32,
}

impl PackedKind {
    const ALL: [Self; 5] = [Self::Bytes, Self::U16, Self::U32, Self::I32, Self::F32];

    pub(super) fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "bytes" => Some(Self::Bytes),
            "packed_u16" => Some(Self::U16),
            "packed_u32" => Some(Self::U32),
            "packed_i32" => Some(Self::I32),
            "packed_f32" => Some(Self::F32),
            _ => None,
        }
    }

    fn width(self) -> usize {
        match self {
            Self::Bytes => 1,
            Self::U16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
        }
    }

    pub(super) fn empty_value(self) -> ComponentValue {
        PackedValues::empty(self).into_value()
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }

    fn accepts(self, number: Number) -> bool {
        match (self, number) {
            (Self::Bytes, Number::Integer(value)) => u8::try_from(value).is_ok(),
            (Self::U16, Number::Integer(value)) => u16::try_from(value).is_ok(),
            (Self::U32, Number::Integer(value)) => u32::try_from(value).is_ok(),
            (Self::I32, Number::Integer(value)) => i32::try_from(value).is_ok(),
            (Self::F32, value) => value.as_f32().is_finite(),
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Number {
    Integer(i64),
    Float(f64),
}

impl Number {
    pub(super) fn from_unsigned(value: u64) -> Self {
        i64::try_from(value).map_or(Self::Float(value as f64), Self::Integer)
    }

    fn as_f32(self) -> f32 {
        match self {
            Self::Integer(value) => value as f32,
            Self::Float(value) => value as f32,
        }
    }
}

pub(super) struct NumberSeed;

impl<'de> DeserializeSeed<'de> for NumberSeed {
    type Value = Number;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Number, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NumberSeed {
    type Value = Number;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a packed number")
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Number, E> {
        Ok(Number::Integer(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Number, E> {
        Ok(Number::from_unsigned(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Number, E> {
        Ok(Number::Float(value))
    }
}

pub(super) struct PackedBuffer {
    values: PackedValues,
    candidates: u8,
}

impl PackedBuffer {
    pub(super) fn read<'de, A: SeqAccess<'de>>(
        mut source: A,
        kind: Option<PackedKind>,
        first: Option<Number>,
        budget: &ComponentValueDecodeBudget,
    ) -> Result<Self, A::Error> {
        let mut buffer = Self {
            values: PackedValues::empty(kind.unwrap_or(PackedKind::Bytes)),
            candidates: kind.map_or_else(
                || PackedKind::ALL.iter().map(|kind| kind.bit()).sum(),
                PackedKind::bit,
            ),
        };
        let known_len = source
            .size_hint()
            .map(|remaining| remaining.saturating_add(usize::from(first.is_some())));
        Self::check_size(budget, known_len.unwrap_or(0), buffer.values.kind())?;
        if let Some(first) = first {
            buffer.push(first, budget, known_len)?;
        }
        while let Some(number) = source.next_element_seed(NumberSeed)? {
            buffer.push(number, budget, known_len)?;
        }
        Ok(buffer)
    }

    fn push<E: de::Error>(
        &mut self,
        number: Number,
        budget: &ComponentValueDecodeBudget,
        known_len: Option<usize>,
    ) -> Result<(), E> {
        for kind in PackedKind::ALL {
            if self.candidates & kind.bit() != 0 && !kind.accepts(number) {
                self.candidates &= !kind.bit();
            }
        }
        let kind = PackedKind::ALL
            .into_iter()
            .find(|kind| self.candidates & kind.bit() != 0)
            .ok_or_else(|| {
                E::custom("packed value is outside its type's range or is not finite")
            })?;
        Self::check_size(
            budget,
            known_len.unwrap_or_default().max(self.values.len() + 1),
            kind,
        )?;
        if self.values.kind() != kind {
            self.recast(kind);
        }
        self.values.push(number);
        Ok(())
    }

    fn check_size<E: de::Error>(
        budget: &ComponentValueDecodeBudget,
        len: usize,
        kind: PackedKind,
    ) -> Result<(), E> {
        budget.check_bytes(len.saturating_mul(kind.width()))
    }

    pub(super) fn finish<E: de::Error>(
        mut self,
        kind: PackedKind,
        budget: &mut ComponentValueDecodeBudget,
    ) -> Result<ComponentValue, E> {
        if self.candidates & kind.bit() == 0 {
            return Err(E::custom(
                "packed value is outside its type's range or is not finite",
            ));
        }
        budget.add_bytes(self.values.len().saturating_mul(kind.width()))?;
        if self.values.kind() != kind {
            self.recast(kind);
        }
        Ok(self.values.into_value())
    }

    fn recast(&mut self, kind: PackedKind) {
        macro_rules! cast {
            ($values:expr) => {
                match kind {
                    PackedKind::Bytes => PackedValues::Bytes(
                        $values.into_iter().map(|number| number as u8).collect(),
                    ),
                    PackedKind::U16 => {
                        PackedValues::U16($values.into_iter().map(|number| number as u16).collect())
                    }
                    PackedKind::U32 => {
                        PackedValues::U32($values.into_iter().map(|number| number as u32).collect())
                    }
                    PackedKind::I32 => {
                        PackedValues::I32($values.into_iter().map(|number| number as i32).collect())
                    }
                    PackedKind::F32 => {
                        PackedValues::F32($values.into_iter().map(|number| number as f32).collect())
                    }
                }
            };
        }
        self.values = match std::mem::replace(&mut self.values, PackedValues::empty(kind)) {
            PackedValues::Bytes(values) => cast!(values),
            PackedValues::U16(values) => cast!(values),
            PackedValues::U32(values) => cast!(values),
            PackedValues::I32(values) => cast!(values),
            PackedValues::F32(values) => PackedValues::F32(values),
        };
    }
}

enum PackedValues {
    Bytes(Vec<u8>),
    U16(Vec<u16>),
    U32(Vec<u32>),
    I32(Vec<i32>),
    F32(Vec<f32>),
}

impl PackedValues {
    fn into_value(self) -> ComponentValue {
        match self {
            Self::Bytes(values) => ComponentValue::Bytes(values),
            Self::U16(values) => ComponentValue::PackedU16(values),
            Self::U32(values) => ComponentValue::PackedU32(values),
            Self::I32(values) => ComponentValue::PackedI32(values),
            Self::F32(values) => ComponentValue::PackedF32(values),
        }
    }

    fn empty(kind: PackedKind) -> Self {
        match kind {
            PackedKind::Bytes => Self::Bytes(Vec::new()),
            PackedKind::U16 => Self::U16(Vec::new()),
            PackedKind::U32 => Self::U32(Vec::new()),
            PackedKind::I32 => Self::I32(Vec::new()),
            PackedKind::F32 => Self::F32(Vec::new()),
        }
    }

    fn kind(&self) -> PackedKind {
        match self {
            Self::Bytes(_) => PackedKind::Bytes,
            Self::U16(_) => PackedKind::U16,
            Self::U32(_) => PackedKind::U32,
            Self::I32(_) => PackedKind::I32,
            Self::F32(_) => PackedKind::F32,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Bytes(values) => values.len(),
            Self::U16(values) => values.len(),
            Self::U32(values) => values.len(),
            Self::I32(values) => values.len(),
            Self::F32(values) => values.len(),
        }
    }

    fn push(&mut self, number: Number) {
        if let Self::F32(values) = self {
            values.push(number.as_f32());
        } else if let Number::Integer(value) = number {
            match self {
                Self::Bytes(values) => values.push(value as u8),
                Self::U16(values) => values.push(value as u16),
                Self::U32(values) => values.push(value as u32),
                Self::I32(values) => values.push(value as i32),
                Self::F32(_) => unreachable!(),
            }
        }
    }
}
