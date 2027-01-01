//! Typed Postcard adapters for the field types supported by Schema.

mod dynamic;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fmt,
    marker::PhantomData,
};

use nara_core::source::{AssetProductRef, AssetRef, AssetReferenceDemand, ImportedProductId};
use nara_core::{
    Aabb3d, Affine3A, AssetId, BoundingSphere, CollisionLayerMask, Color, EntityUuid, IVec3,
    InputSeatId, LinearRgb, Mat3, Mat4, Quat, Ray3d, RenderLayerMask, UVec3, Vec2, Vec3, Vec4,
};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeSeed, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq, SerializeTuple},
};
use uuid::Uuid;

use crate::{Bytes, ComponentCodecError, PackedF32, PackedI32, PackedU16, PackedU32};

/// An identity reference stored in a typed Postcard component payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostcardReference {
    Asset {
        reference: AssetProductRef,
        demand: AssetReferenceDemand,
    },
    Entity(EntityUuid),
}

impl PostcardReference {
    #[must_use]
    pub const fn asset(reference: AssetProductRef, demand: AssetReferenceDemand) -> Self {
        Self::Asset { reference, demand }
    }

    #[must_use]
    pub const fn immediate_asset(reference: AssetProductRef) -> Self {
        Self::Asset {
            reference,
            demand: AssetReferenceDemand::Immediate,
        }
    }

    #[must_use]
    pub const fn deferred_asset(reference: AssetProductRef) -> Self {
        Self::Asset {
            reference,
            demand: AssetReferenceDemand::Deferred,
        }
    }
}

#[doc(hidden)]
pub trait PostcardField: Sized {
    const HAS_REFERENCES: bool = false;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error>;
    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error>;

    fn visit_references(
        &self,
        _visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        Ok(())
    }
}

pub struct WriteField<'a, T> {
    value: &'a T,
    depth: usize,
    budget: RefCell<&'a mut PostcardElementBudget>,
}

impl<'a, T> WriteField<'a, T> {
    pub fn new(value: &'a T, depth: usize, budget: &'a mut PostcardElementBudget) -> Self {
        Self {
            value,
            depth,
            budget: RefCell::new(budget),
        }
    }
}

impl<T: PostcardField> Serialize for WriteField<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value
            .write(serializer, self.depth, &mut self.budget.borrow_mut())
    }
}

/// Shared collection limit for untrusted typed payloads.
pub const DEFAULT_MAX_POSTCARD_ELEMENTS: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostcardLimits {
    pub max_elements: usize,
}

impl PostcardLimits {
    #[must_use]
    pub const fn new(max_elements: usize) -> Self {
        Self { max_elements }
    }
}

impl Default for PostcardLimits {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_POSTCARD_ELEMENTS)
    }
}

/// Shared element budget for a complete typed component payload.
#[doc(hidden)]
pub struct PostcardElementBudget {
    remaining: usize,
    exceeded: bool,
}

impl Default for PostcardElementBudget {
    fn default() -> Self {
        Self::with_limit(DEFAULT_MAX_POSTCARD_ELEMENTS)
    }
}

impl PostcardElementBudget {
    #[must_use]
    pub const fn with_limit(limit: usize) -> Self {
        Self {
            remaining: limit,
            exceeded: false,
        }
    }

    pub(crate) fn reserve(&mut self, count: usize) -> Result<(), ElementBudgetExceeded> {
        let Some(remaining) = self.remaining.checked_sub(count) else {
            self.exceeded = true;
            return Err(ElementBudgetExceeded);
        };
        self.remaining = remaining;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn field_error(&mut self, field: &str, error: postcard::Error) -> ComponentCodecError {
        if std::mem::take(&mut self.exceeded) {
            ElementBudgetExceeded.at_field(field)
        } else {
            binary_error(field, error)
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Postcard collection element budget exceeded")]
pub(crate) struct ElementBudgetExceeded;

impl ElementBudgetExceeded {
    fn at_field(self, field: &str) -> ComponentCodecError {
        ComponentCodecError::ElementBudgetExceeded {
            field: field.into(),
        }
    }
}

struct FieldSeed<'a, T> {
    depth: usize,
    budget: &'a mut PostcardElementBudget,
    value: PhantomData<T>,
}

impl<'de, T: PostcardField> DeserializeSeed<'de> for FieldSeed<'_, T> {
    type Value = T;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        T::read(deserializer, self.depth, self.budget)
    }
}

pub fn read_tuple_field<'de, T: PostcardField, A: SeqAccess<'de>>(
    source: &mut A,
    depth: usize,
    budget: &mut PostcardElementBudget,
    field: &str,
) -> Result<T, A::Error> {
    source
        .next_element_seed(FieldSeed {
            depth,
            budget,
            value: PhantomData,
        })?
        .ok_or_else(|| serde::de::Error::custom(format_args!("missing Postcard field '{field}'")))
}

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

impl PostcardField for CollisionLayerMask {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        u64::from(self.0).write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let raw = u64::read(deserializer, depth, budget)?;
        let value = crate::ComponentValue::U64(raw);
        <Self as crate::SchemaValue>::decode((&value).into(), "<bitmask>")
            .map_err(serde::de::Error::custom)
    }
}

impl PostcardField for InputSeatId {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        self.get().write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        u32::read(deserializer, depth, budget).map(Self::new)
    }
}

impl PostcardField for RenderLayerMask {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        self.bits().write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        u64::read(deserializer, depth, budget).map(Self::from_bits)
    }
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

/// Object-safe projection of the typed writer used by derived component codecs.
#[doc(hidden)]
pub trait WritePostcardField {
    fn write_field(
        &self,
        bytes: &mut Vec<u8>,
        id: &str,
        budget: &mut PostcardElementBudget,
    ) -> Result<(), ComponentCodecError>;
}

impl<T: PostcardField> WritePostcardField for T {
    fn write_field(
        &self,
        bytes: &mut Vec<u8>,
        id: &str,
        budget: &mut PostcardElementBudget,
    ) -> Result<(), ComponentCodecError> {
        write_postcard_field_with_budget(bytes, self, id, budget)
    }
}

#[doc(hidden)]
#[inline(never)]
pub fn encode_postcard_fields(
    fields: &[(&str, &dyn WritePostcardField)],
    limits: PostcardLimits,
) -> Result<Vec<u8>, ComponentCodecError> {
    let mut bytes = Vec::new();
    let mut budget = PostcardElementBudget::with_limit(limits.max_elements);
    for &(id, value) in fields {
        value.write_field(&mut bytes, id, &mut budget)?;
    }
    Ok(bytes)
}

pub fn write_postcard_field<T: PostcardField>(
    bytes: &mut Vec<u8>,
    value: &T,
    field: &str,
) -> Result<(), ComponentCodecError> {
    write_postcard_field_with_budget(bytes, value, field, &mut PostcardElementBudget::default())
}

pub fn write_postcard_field_with_budget<T: PostcardField>(
    bytes: &mut Vec<u8>,
    value: &T,
    field: &str,
    budget: &mut PostcardElementBudget,
) -> Result<(), ComponentCodecError> {
    write_postcard_field_at_depth(bytes, value, field, 0, budget)
}

fn write_postcard_field_at_depth<T: PostcardField>(
    bytes: &mut Vec<u8>,
    value: &T,
    field: &str,
    depth: usize,
    budget: &mut PostcardElementBudget,
) -> Result<(), ComponentCodecError> {
    postcard::to_io(&WriteField::new(value, depth, budget), bytes)
        .map(|_| ())
        .map_err(|error| budget.field_error(field, error))
}

pub fn read_postcard_field<T: PostcardField>(
    bytes: &mut &[u8],
    field: &str,
) -> Result<T, ComponentCodecError> {
    read_postcard_field_with_budget(bytes, field, &mut PostcardElementBudget::default())
}

pub fn read_postcard_field_with_budget<T: PostcardField>(
    bytes: &mut &[u8],
    field: &str,
    budget: &mut PostcardElementBudget,
) -> Result<T, ComponentCodecError> {
    let mut value = None;
    read_field_frame(bytes, field, budget, &mut |de, budget| {
        value = Some(T::read(de, 0, budget)?);
        Ok(())
    })?;
    Ok(value.expect("successful field reader produced a value"))
}

type FieldDeserializer<'de> = postcard::Deserializer<'de, postcard::de_flavors::Slice<'de>>;

#[inline(never)]
fn read_field_frame<'de>(
    bytes: &mut &'de [u8],
    field: &str,
    budget: &mut PostcardElementBudget,
    read: &mut dyn FnMut(
        &mut FieldDeserializer<'de>,
        &mut PostcardElementBudget,
    ) -> Result<(), postcard::Error>,
) -> Result<(), ComponentCodecError> {
    let mut deserializer = postcard::Deserializer::from_bytes(bytes);
    read(&mut deserializer, budget).map_err(|error| budget.field_error(field, error))?;
    *bytes = deserializer
        .finalize()
        .map_err(|error| binary_error(field, error))?;
    Ok(())
}

pub fn finish_postcard(remaining: &[u8]) -> Result<(), ComponentCodecError> {
    if remaining.is_empty() {
        Ok(())
    } else {
        Err(ComponentCodecError::Message(
            "unexpected trailing bytes in component Postcard payload".into(),
        ))
    }
}

pub fn visit_postcard_field_references<T: PostcardField>(
    value: &T,
    visit: &mut dyn FnMut(PostcardReference),
) -> Result<(), ComponentCodecError> {
    if T::HAS_REFERENCES {
        value.visit_references(visit)?;
    }
    Ok(())
}

pub fn visit_postcard_field_references_with_demand<T: PostcardField>(
    value: &T,
    demand: Option<AssetReferenceDemand>,
    visit: &mut dyn FnMut(PostcardReference),
) -> Result<(), ComponentCodecError> {
    if !T::HAS_REFERENCES {
        return Ok(());
    }
    visit_with_demand(&|visitor| value.visit_references(visitor), demand, visit)
}

type VisitReferences<'a> =
    dyn Fn(&mut dyn FnMut(PostcardReference)) -> Result<(), ComponentCodecError> + 'a;

#[inline(never)]
fn visit_with_demand(
    references: &VisitReferences<'_>,
    demand: Option<AssetReferenceDemand>,
    visit: &mut dyn FnMut(PostcardReference),
) -> Result<(), ComponentCodecError> {
    match demand {
        Some(override_demand) => references(&mut |reference| {
            let reference = match reference {
                PostcardReference::Asset { reference, .. } => {
                    PostcardReference::asset(reference, override_demand)
                }
                entity @ PostcardReference::Entity(_) => entity,
            };
            visit(reference);
        }),
        None => references(visit),
    }
}

#[cold]
#[inline(never)]
fn binary_error(field: &str, error: postcard::Error) -> ComponentCodecError {
    ComponentCodecError::invalid_field(field, format!("a typed Postcard value ({error})"))
}

#[doc(hidden)]
pub trait PostcardChoice {
    fn choice(&self) -> Option<&str>;
}

impl PostcardChoice for String {
    fn choice(&self) -> Option<&str> {
        Some(self)
    }
}

impl PostcardChoice for Option<String> {
    fn choice(&self) -> Option<&str> {
        self.as_deref()
    }
}

pub fn check_postcard_choice(
    value: &impl PostcardChoice,
    field: &str,
    choices: &[&str],
) -> Result<(), ComponentCodecError> {
    if let Some(value) = value.choice()
        && !choices.contains(&value)
    {
        return Err(ComponentCodecError::invalid_field(
            field,
            "a declared string choice",
        ));
    }
    Ok(())
}

macro_rules! native_field {
    ($($native:ty),+) => {$(
        impl PostcardField for $native {
            fn write<S: Serializer>(&self, serializer: S, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<S::Ok, S::Error> {
                self.serialize(serializer)
            }

            fn read<'de, D: Deserializer<'de>>(deserializer: D, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<Self, D::Error> {
                Self::deserialize(deserializer)
            }
        }
    )+};
}

native_field!(bool, String, i8, i16, i32, i64, u8, u16, u32, u64);

macro_rules! finite_float {
    ($($native:ty),+) => {$(
        impl PostcardField for $native {
            fn write<S: Serializer>(&self, serializer: S, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<S::Ok, S::Error> {
                if !self.is_finite() {
                    return Err(serde::ser::Error::custom("expected a finite float"));
                }
                self.serialize(serializer)
            }

            fn read<'de, D: Deserializer<'de>>(deserializer: D, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<Self, D::Error> {
                let value = Self::deserialize(deserializer)?;
                if value.is_finite() {
                    Ok(value)
                } else {
                    Err(serde::de::Error::custom("expected a finite float"))
                }
            }
        }
    )+};
}

finite_float!(f32, f64);

macro_rules! math_field {
    ($native:ty, $new:ident, $count:literal, $($channel:ident),+) => {
        impl PostcardField for $native {
            fn write<S: Serializer>(
                &self,
                serializer: S,
                _depth: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<S::Ok, S::Error> {
                let mut tuple = serializer.serialize_tuple($count)?;
                $(tuple.serialize_element(&WriteField::new(&self.$channel, 0, budget))?;)+
                tuple.end()
            }

            fn read<'de, D: Deserializer<'de>>(
                deserializer: D,
                _depth: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<Self, D::Error> {
                struct ReadMath<'a>(&'a mut PostcardElementBudget);

                impl<'de> Visitor<'de> for ReadMath<'_> {
                    type Value = $native;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str(stringify!($native))
                    }

                    fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
                        $(let $channel = read_tuple_field(&mut source, 0, self.0, stringify!($channel))?;)+
                        Ok(<$native>::$new($($channel),+))
                    }
                }

                deserializer.deserialize_tuple($count, ReadMath(budget))
            }
        }
    };
}

math_field!(Vec2, new, 2, x, y);
math_field!(Vec3, new, 3, x, y, z);
math_field!(Vec4, new, 4, x, y, z, w);
math_field!(Color, rgba, 4, r, g, b, a);
math_field!(LinearRgb, new, 3, r, g, b);
math_field!(IVec3, new, 3, x, y, z);
math_field!(UVec3, new, 3, x, y, z);
math_field!(Quat, from_xyzw, 4, x, y, z, w);
math_field!(Mat3, from_cols, 3, x_axis, y_axis, z_axis);
math_field!(Mat4, from_cols, 4, x_axis, y_axis, z_axis, w_axis);

fn write_pair<S: Serializer>(
    serializer: S,
    budget: &mut PostcardElementBudget,
    first: &impl PostcardField,
    second: &impl PostcardField,
) -> Result<S::Ok, S::Error> {
    let mut tuple = serializer.serialize_tuple(2)?;
    tuple.serialize_element(&WriteField::new(first, 0, budget))?;
    tuple.serialize_element(&WriteField::new(second, 0, budget))?;
    tuple.end()
}

fn read_pair<'de, A: PostcardField, B: PostcardField, D: Deserializer<'de>>(
    deserializer: D,
    budget: &mut PostcardElementBudget,
    first_name: &'static str,
    second_name: &'static str,
) -> Result<(A, B), D::Error> {
    struct ReadPair<'a, A, B>(
        &'a mut PostcardElementBudget,
        &'static str,
        &'static str,
        PhantomData<(A, B)>,
    );

    impl<'de, A: PostcardField, B: PostcardField> Visitor<'de> for ReadPair<'_, A, B> {
        type Value = (A, B);

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a two-field Postcard geometry record")
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut source: S) -> Result<Self::Value, S::Error> {
            let first = read_tuple_field(&mut source, 0, self.0, self.1)?;
            let second = read_tuple_field(&mut source, 0, self.0, self.2)?;
            Ok((first, second))
        }
    }

    deserializer.deserialize_tuple(2, ReadPair(budget, first_name, second_name, PhantomData))
}

impl PostcardField for Affine3A {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(
            serializer,
            budget,
            &Mat3::from(self.matrix3),
            &Vec3::from(self.translation),
        )
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (linear, translation) = read_pair(deserializer, budget, "linear", "translation")?;
        Ok(Self::from_mat3_translation(linear, translation))
    }
}

impl PostcardField for Ray3d {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(serializer, budget, &self.origin(), &self.direction())
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (origin, direction) = read_pair(deserializer, budget, "origin", "direction")?;
        Self::new(origin, direction)
            .ok_or_else(|| serde::de::Error::custom("expected a ray with nonzero direction"))
    }
}

impl PostcardField for Aabb3d {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(serializer, budget, &self.min(), &self.max())
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (min, max) = read_pair(deserializer, budget, "min", "max")?;
        Self::new(min, max)
            .ok_or_else(|| serde::de::Error::custom("expected ordered bounding box corners"))
    }
}

impl PostcardField for BoundingSphere {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(serializer, budget, &self.center(), &self.radius())
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (center, radius) = read_pair(deserializer, budget, "center", "radius")?;
        Self::new(center, radius)
            .ok_or_else(|| serde::de::Error::custom("expected a nonnegative sphere radius"))
    }
}

macro_rules! uuid_field {
    ($($native:ty => $reference:expr),+) => {$(
        impl PostcardField for $native {
            const HAS_REFERENCES: bool = true;

            fn write<S: Serializer>(&self, serializer: S, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<S::Ok, S::Error> {
                self.as_uuid().as_bytes().serialize(serializer)
            }

            fn read<'de, D: Deserializer<'de>>(deserializer: D, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<Self, D::Error> {
                let bytes = <[u8; 16]>::deserialize(deserializer)?;
                Self::try_from_uuid(Uuid::from_bytes(bytes)).map_err(serde::de::Error::custom)
            }

            fn visit_references(
                &self,
                visit: &mut dyn FnMut(PostcardReference),
            ) -> Result<(), ComponentCodecError> {
                visit(($reference)(*self));
                Ok(())
            }
        }
    )+};
}

uuid_field!(
    AssetId => |id| PostcardReference::immediate_asset(AssetProductRef::primary(id)),
    EntityUuid => PostcardReference::Entity
);

#[derive(Deserialize, Serialize)]
enum AssetLocator<'a> {
    Path(&'a str),
    StableId([u8; 16]),
    Product([u8; 16], Option<[u8; 16]>),
}

impl PostcardField for AssetRef {
    const HAS_REFERENCES: bool = true;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        _budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        let locator = match self {
            Self::Path(path) => AssetLocator::Path(path.as_str()),
            Self::StableId(id) => AssetLocator::StableId(*id.as_uuid().as_bytes()),
            Self::Product(reference) => AssetLocator::Product(
                *reference.source_id().as_uuid().as_bytes(),
                reference
                    .product()
                    .as_subproduct()
                    .map(|uuid| *uuid.as_bytes()),
            ),
        };
        locator.serialize(serializer)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        _budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        match AssetLocator::deserialize(deserializer)? {
            AssetLocator::Path(path) => Self::path(path).map_err(serde::de::Error::custom),
            AssetLocator::StableId(bytes) => AssetId::try_from_uuid(Uuid::from_bytes(bytes))
                .map(Self::StableId)
                .map_err(serde::de::Error::custom),
            AssetLocator::Product(source, product) => {
                let product = match product {
                    Some(bytes) => ImportedProductId::subproduct(Uuid::from_bytes(bytes))
                        .map_err(serde::de::Error::custom)?,
                    None => ImportedProductId::PRIMARY,
                };
                let source = AssetId::try_from_uuid(Uuid::from_bytes(source))
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::product(AssetProductRef::new(source, product)))
            }
        }
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        visit(PostcardReference::immediate_asset(referenced_product(
            self,
            "<asset-ref>",
        )?));
        Ok(())
    }
}

impl PostcardField for AssetProductRef {
    const HAS_REFERENCES: bool = true;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        let reference = if self.is_primary() {
            AssetRef::StableId(self.source_id())
        } else {
            AssetRef::Product(*self)
        };
        reference.write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        referenced_product(
            &AssetRef::read(deserializer, depth, budget)?,
            "<asset-product>",
        )
        .map_err(serde::de::Error::custom)
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        visit(PostcardReference::immediate_asset(*self));
        Ok(())
    }
}

fn referenced_product(
    reference: &AssetRef,
    field: &str,
) -> Result<AssetProductRef, ComponentCodecError> {
    match reference {
        AssetRef::StableId(id) => Some(AssetProductRef::primary(*id)),
        AssetRef::Product(reference) => Some(*reference),
        AssetRef::Path(_) => None,
    }
    .ok_or_else(|| {
        ComponentCodecError::invalid_field(field, "a non-nil asset UUID or explicit product")
    })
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
