//! Typed Postcard adapters for the field types supported by Schema.

mod collections;
mod dynamic;
mod primitives;

use crate::ComponentCodecError;
use nara_core::{
    EntityUuid,
    source::{AssetProductRef, AssetRef, AssetReferenceDemand},
};
use serde::{
    Deserializer, Serialize, Serializer,
    de::{DeserializeSeed, SeqAccess},
};
use std::{cell::RefCell, marker::PhantomData};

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
