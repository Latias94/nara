//! Budgeted Postcard collections, optional fields and packed blocks.

use super::{
    FieldSeed, PostcardElementBudget, PostcardField, PostcardReference, WriteField,
    read_tuple_field, visit_postcard_field_references,
};
use crate::{Bytes, ComponentCodecError, PackedF32, PackedI32, PackedU16, PackedU32};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeSeed, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    marker::PhantomData,
};

/// Reads a Postcard length-prefixed collection by splitting the varint `usize` length from the
/// element stream so `PostcardElementBudget::reserve` rejects oversized zero-byte collections before
/// decoding any element (`postcard`'s `SeqAccess::size_hint` intentionally returns `None`).
trait CountedCollectionVisitor<'de>: Sized {
    type Value;

    fn read_items<D: Deserializer<'de>>(
        self,
        deserializer: D,
        len: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self::Value, D::Error>;
}

fn read_counted_collection<'de, D, C>(
    deserializer: D,
    budget: &mut PostcardElementBudget,
    visitor: C,
) -> Result<C::Value, D::Error>
where
    D: Deserializer<'de>,
    C: CountedCollectionVisitor<'de>,
{
    struct ItemsSeed<'a, C> {
        len: usize,
        budget: &'a mut PostcardElementBudget,
        visitor: C,
    }

    impl<'de, C: CountedCollectionVisitor<'de>> DeserializeSeed<'de> for ItemsSeed<'_, C> {
        type Value = C::Value;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            self.visitor.read_items(deserializer, self.len, self.budget)
        }
    }

    struct HeaderVisitor<'a, C> {
        budget: &'a mut PostcardElementBudget,
        visitor: C,
    }

    impl<'de, C: CountedCollectionVisitor<'de>> Visitor<'de> for HeaderVisitor<'_, C> {
        type Value = C::Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a length-prefixed Postcard collection")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let len: usize = source
                .next_element()?
                .ok_or_else(|| serde::de::Error::custom("missing Postcard collection length"))?;
            self.budget.reserve(len).map_err(serde::de::Error::custom)?;
            source
                .next_element_seed(ItemsSeed {
                    len,
                    budget: self.budget,
                    visitor: self.visitor,
                })?
                .ok_or_else(|| serde::de::Error::custom("missing Postcard collection payload"))
        }
    }

    deserializer.deserialize_tuple(2, HeaderVisitor { budget, visitor })
}

impl<T: Ord + PostcardField> PostcardField for BTreeSet<T> {
    const HAS_REFERENCES: bool = T::HAS_REFERENCES;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        budget
            .reserve(self.len())
            .map_err(serde::ser::Error::custom)?;
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for item in self {
            sequence.serialize_element(&WriteField::new(item, depth + 1, budget))?;
        }
        sequence.end()
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        struct ReadSetItems<T>(usize, PhantomData<T>);

        impl<'de, T: Ord + PostcardField> CountedCollectionVisitor<'de> for ReadSetItems<T> {
            type Value = BTreeSet<T>;

            fn read_items<D2: Deserializer<'de>>(
                self,
                deserializer: D2,
                len: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<Self::Value, D2::Error> {
                struct ReadSet<'a, T>(usize, &'a mut PostcardElementBudget, PhantomData<T>);

                impl<'de, T: Ord + PostcardField> Visitor<'de> for ReadSet<'_, T> {
                    type Value = BTreeSet<T>;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a strictly ascending Postcard set")
                    }

                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut source: A,
                    ) -> Result<Self::Value, A::Error> {
                        let mut values = BTreeSet::new();
                        while let Some(item) = source.next_element_seed(FieldSeed {
                            depth: self.0 + 1,
                            budget: self.1,
                            value: PhantomData,
                        })? {
                            if values.last().is_some_and(|last| last >= &item) {
                                return Err(serde::de::Error::custom(
                                    "Postcard set is not strictly ascending",
                                ));
                            }
                            values.insert(item);
                        }
                        Ok(values)
                    }
                }

                deserializer.deserialize_tuple(len, ReadSet(self.0, budget, PhantomData))
            }
        }

        read_counted_collection(deserializer, budget, ReadSetItems(depth, PhantomData))
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        for item in self {
            visit_postcard_field_references(item, visit)?;
        }
        Ok(())
    }
}

impl<T: PostcardField> PostcardField for Option<T> {
    const HAS_REFERENCES: bool = T::HAS_REFERENCES;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        self.as_ref()
            .map(|value| WriteField::new(value, depth, budget))
            .serialize(serializer)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        struct ReadOption<'a, T>(usize, &'a mut PostcardElementBudget, PhantomData<T>);

        impl<'de, T: PostcardField> Visitor<'de> for ReadOption<'_, T> {
            type Value = Option<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an optional field")
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                T::read(deserializer, self.0, self.1).map(Some)
            }
        }

        deserializer.deserialize_option(ReadOption(depth, budget, PhantomData))
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        if let Some(value) = self {
            value.visit_references(visit)?;
        }
        Ok(())
    }
}

impl<T: PostcardField> PostcardField for Vec<T> {
    const HAS_REFERENCES: bool = T::HAS_REFERENCES;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        budget
            .reserve(self.len())
            .map_err(serde::ser::Error::custom)?;
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for value in self {
            sequence.serialize_element(&WriteField::new(value, depth + 1, budget))?;
        }
        sequence.end()
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        struct ReadListItems<T>(usize, PhantomData<T>);

        impl<'de, T: PostcardField> CountedCollectionVisitor<'de> for ReadListItems<T> {
            type Value = Vec<T>;

            fn read_items<D2: Deserializer<'de>>(
                self,
                deserializer: D2,
                len: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<Self::Value, D2::Error> {
                struct ReadList<'a, T>(usize, &'a mut PostcardElementBudget, PhantomData<T>);

                impl<'de, T: PostcardField> Visitor<'de> for ReadList<'_, T> {
                    type Value = Vec<T>;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a field list")
                    }

                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut source: A,
                    ) -> Result<Self::Value, A::Error> {
                        let mut values = Vec::new();
                        while let Some(value) = source.next_element_seed(FieldSeed {
                            depth: self.0 + 1,
                            budget: self.1,
                            value: PhantomData,
                        })? {
                            values.push(value);
                        }
                        Ok(values)
                    }
                }

                deserializer.deserialize_tuple(len, ReadList(self.0, budget, PhantomData))
            }
        }

        read_counted_collection(deserializer, budget, ReadListItems(depth, PhantomData))
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        for value in self {
            value.visit_references(visit)?;
        }
        Ok(())
    }
}

impl<T: PostcardField> PostcardField for BTreeMap<String, T> {
    const HAS_REFERENCES: bool = T::HAS_REFERENCES;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        budget
            .reserve(self.len())
            .map_err(serde::ser::Error::custom)?;
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (name, value) in self {
            map.serialize_entry(name, &WriteField::new(value, depth + 1, budget))?;
        }
        map.end()
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        struct ReadMapItems<T>(usize, PhantomData<T>);

        impl<'de, T: PostcardField> CountedCollectionVisitor<'de> for ReadMapItems<T> {
            type Value = BTreeMap<String, T>;

            fn read_items<D2: Deserializer<'de>>(
                self,
                deserializer: D2,
                len: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<Self::Value, D2::Error> {
                struct EntrySeed<'a, T>(usize, &'a mut PostcardElementBudget, PhantomData<T>);

                impl<'de, T: PostcardField> DeserializeSeed<'de> for EntrySeed<'_, T> {
                    type Value = (String, T);

                    fn deserialize<D3: Deserializer<'de>>(
                        self,
                        deserializer: D3,
                    ) -> Result<Self::Value, D3::Error> {
                        struct EntryVisitor<'a, T>(
                            usize,
                            &'a mut PostcardElementBudget,
                            PhantomData<T>,
                        );

                        impl<'de, T: PostcardField> Visitor<'de> for EntryVisitor<'_, T> {
                            type Value = (String, T);

                            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                                formatter.write_str("a Postcard map entry")
                            }

                            fn visit_seq<A: SeqAccess<'de>>(
                                self,
                                mut source: A,
                            ) -> Result<Self::Value, A::Error> {
                                let key = read_tuple_field(&mut source, self.0, self.1, "key")?;
                                let value = read_tuple_field(&mut source, self.0, self.1, "value")?;
                                Ok((key, value))
                            }
                        }

                        deserializer.deserialize_tuple(2, EntryVisitor(self.0, self.1, PhantomData))
                    }
                }

                struct ReadMap<'a, T>(usize, &'a mut PostcardElementBudget, PhantomData<T>);

                impl<'de, T: PostcardField> Visitor<'de> for ReadMap<'_, T> {
                    type Value = BTreeMap<String, T>;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a map with strictly ascending keys")
                    }

                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut source: A,
                    ) -> Result<Self::Value, A::Error> {
                        let mut values = BTreeMap::new();
                        while let Some((key, value)) =
                            source.next_element_seed(EntrySeed(self.0 + 1, self.1, PhantomData))?
                        {
                            if values
                                .last_key_value()
                                .is_some_and(|(previous, _)| previous >= &key)
                            {
                                return Err(serde::de::Error::custom(
                                    "unordered or duplicate map key",
                                ));
                            }
                            values.insert(key, value);
                        }
                        Ok(values)
                    }
                }

                deserializer.deserialize_tuple(len, ReadMap(self.0, budget, PhantomData))
            }
        }

        read_counted_collection(deserializer, budget, ReadMapItems(depth, PhantomData))
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        for value in self.values() {
            value.visit_references(visit)?;
        }
        Ok(())
    }
}

macro_rules! packed_field {
    ($native:ty, $element:ty, $is_valid:expr) => {
        impl PostcardField for $native {
            fn write<S: Serializer>(
                &self,
                serializer: S,
                _depth: usize,
                _budget: &mut PostcardElementBudget,
            ) -> Result<S::Ok, S::Error> {
                if !($is_valid)(self.0.as_slice()) {
                    return Err(serde::ser::Error::custom("expected finite packed floats"));
                }
                #[cfg(target_endian = "little")]
                return serializer.serialize_bytes(bytemuck::cast_slice(&self.0));
                #[cfg(target_endian = "big")]
                {
                    let bytes = self
                        .0
                        .iter()
                        .flat_map(|value| value.to_le_bytes())
                        .collect::<Vec<_>>();
                    serializer.serialize_bytes(&bytes)
                }
            }

            fn read<'de, D: Deserializer<'de>>(
                deserializer: D,
                _depth: usize,
                _budget: &mut PostcardElementBudget,
            ) -> Result<Self, D::Error> {
                let bytes = <&[u8]>::deserialize(deserializer)?;
                const WIDTH: usize = std::mem::size_of::<$element>();
                let (chunks, remainder) = bytes.as_chunks::<WIDTH>();
                if !remainder.is_empty() {
                    return Err(serde::de::Error::custom("invalid packed block byte length"));
                }
                let values = chunks
                    .iter()
                    .copied()
                    .map(<$element>::from_le_bytes)
                    .collect::<Vec<_>>();
                if !($is_valid)(&values) {
                    return Err(serde::de::Error::custom("expected finite packed floats"));
                }
                Ok(Self(values))
            }
        }
    };
}

packed_field!(PackedU16, u16, |_| true);
packed_field!(PackedU32, u32, |_| true);
packed_field!(PackedI32, i32, |_| true);
packed_field!(PackedF32, f32, |values: &[f32]| values
    .iter()
    .all(|value| value.is_finite()));

impl PostcardField for Bytes {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        _budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        _budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let bytes = <&[u8]>::deserialize(deserializer)?;
        Ok(Self(bytes.to_vec()))
    }
}
