//! Native component and field codecs.

mod math;

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use nara_core::source::{AssetProductRef, AssetRef};
use nara_core::{
    AssetId, CollisionLayerMask, Color, EntityUuid, InputSeatId, LinearRgb, RenderLayerMask,
};

use crate::{
    AssetReferenceDemand, Bytes, ComponentCodecError, ComponentFieldEditorHint, ComponentFieldPath,
    ComponentFieldPathError, ComponentFieldPathSegment, ComponentFieldSchema,
    ComponentNumericDomain, ComponentRecordSchema, ComponentValue, ComponentValueError,
    ComponentValueKind, ComponentValueRef, ComponentValueShape, PackedF32, PackedI32, PackedU16,
    PackedU32, TypeSchema, schema::validate_dynamic_map, validate_component_value,
};

pub trait Schema: Send + Sync + Sized + 'static {
    /// The stable schema identifier also used to register this type with an app.
    const COMPONENT_ID: &'static str;

    /// Opt into field-local transaction setters. Implementations must stage into the
    /// supplied complete candidate without running whole-component validation. Otherwise
    /// transactions decode the final candidate once, allowing cross-field invariants.
    #[doc(hidden)]
    const NATIVE_TRANSACTION_FIELDS: bool = false;

    /// Returns the component's metadata. Handwritten native Postcard codecs declare support
    /// with [`TypeSchema::with_postcard_codec`] in every build.
    fn type_schema() -> Result<TypeSchema, ComponentCodecError>;

    /// Borrows shared metadata when the codec supports caching.
    fn cached_type_schema() -> Result<Cow<'static, TypeSchema>, ComponentCodecError> {
        Self::type_schema().map(Cow::Owned)
    }

    /// Decodes the current component's stored fields without applying them to a world.
    /// Resolve the record's schema version before calling this codec.
    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError>;

    /// Encodes the current component's authored fields.
    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError>;

    /// Reads a field by its path relative to this component.
    fn get_field(&self, path: &ComponentFieldPath) -> Result<ComponentValue, ComponentCodecError> {
        let schema = Self::cached_type_schema()?;
        if !path.is_empty() && schema.field_at_path(path).is_none() {
            return Err(ComponentCodecError::missing_field(path.to_string()));
        }
        Ok(self
            .encode_component()?
            .read_path_with_schema(path, &schema)?)
    }

    /// Replaces an editable field by its path relative to this component.
    fn set_field(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<(), ComponentCodecError> {
        let schema = Self::cached_type_schema()?;
        let field = schema
            .field_at_path(path)
            .ok_or_else(|| ComponentCodecError::missing_field(path.to_string()))?;
        ensure_editable(field, path)?;
        let mut encoded = self.encode_component()?;
        encoded.replace_path_with_schema(path, value, &schema)?;
        validate_component_value(&schema, &encoded)?;
        *self = Self::decode_component((&encoded).into())?;
        Ok(())
    }

    /// Prepares a validated write against this component and any earlier writes in the batch.
    /// Supply an initially empty `staged` value per component, and commit the returned writes in
    /// preparation order. Derived schemas update the native field directly so skipped fields survive.
    #[doc(hidden)]
    fn prepare_field_write(
        &self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<PreparedFieldWrite<Self>, ComponentCodecError> {
        let field = schema
            .field_at_path(path)
            .ok_or_else(|| ComponentCodecError::missing_field(path.to_string()))?;
        ensure_editable(field, path)?;
        // Keep earlier writes intact until both validation and native decoding succeed.
        let mut encoded = match staged.as_ref() {
            Some(value) => Cow::Borrowed(value),
            None => Cow::Owned(self.encode_component()?),
        };
        let resolved = encoded.resolve_replace_path(path, schema)?;
        let changed = stage_path(&mut encoded, &resolved, value)?;
        validate_component_value(schema, encoded.as_ref())?;
        let write = if changed {
            let decoded = Self::decode_component(encoded.as_ref().into())?;
            Some(Box::new(move |component: &mut Self| *component = decoded) as _)
        } else {
            None
        };
        if let Cow::Owned(candidate) = encoded {
            *staged = Some(candidate);
        }
        Ok(write)
    }

    /// Stages one field write onto a complete candidate snapshot without running component-level
    /// validators yet. Callers batching multiple field updates validate the final staged value
    /// with [`crate::validate_component_value`] before committing.
    #[doc(hidden)]
    fn prepare_field_write_unvalidated(
        &self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<PreparedFieldWrite<Self>, ComponentCodecError> {
        if Self::NATIVE_TRANSACTION_FIELDS {
            return self.prepare_field_write(path, value, schema, staged);
        }
        let stage =
            |encoded: &mut ComponentValue| stage_component_field(encoded, schema, path, value);
        if let Some(encoded) = staged {
            stage(encoded)?;
        } else {
            let mut encoded = self.encode_component()?;
            stage(&mut encoded)?;
            *staged = Some(encoded);
        }
        // Whole-value codecs prepare one replacement only after the batch validates.
        Ok(None)
    }

    #[doc(hidden)]
    fn prepare_native_field<T: SchemaValue>(
        native: &T,
        path: &ComponentFieldPath,
        value: ComponentValue,
        field: &ComponentFieldSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<PreparedFieldWrite<T>, ComponentCodecError> {
        let Some((encoded, resolved)) = stage_native_field(
            native,
            T::HAS_NESTED_OPTION,
            path,
            value,
            field,
            staged.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let id = field.id().as_str();
        let prepared = T::prepare_update_path(&encoded, resolved.segments(), id)?;
        if field.path().is_empty() {
            // Transparent records and top-level enums encode the field as the root value.
            *staged = Some(encoded);
        } else if let ComponentValue::Map(fields) =
            staged.get_or_insert_with(|| ComponentValue::Map(BTreeMap::new()))
        {
            fields.insert(id.to_owned(), encoded);
        }
        Ok(Some(prepared))
    }

    /// Encodes one complete component payload in declaration order, without field names.
    #[cfg(feature = "postcard")]
    fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
        Err(ComponentCodecError::PostcardUnavailable)
    }

    /// Decodes exactly one complete component payload. The enclosing format checks the schema hash.
    #[cfg(feature = "postcard")]
    fn decode_postcard(_bytes: &[u8]) -> Result<Self, ComponentCodecError> {
        Err(ComponentCodecError::PostcardUnavailable)
    }

    /// Encodes with one shared collection budget. Handwritten codecs with collections
    /// must implement this method to support a caller-selected budget.
    #[cfg(feature = "postcard")]
    fn encode_postcard_with_limits(
        &self,
        _limits: crate::PostcardLimits,
    ) -> Result<Vec<u8>, ComponentCodecError> {
        self.encode_postcard()
    }

    /// Decodes exactly one payload under an explicit collection budget.
    /// Handwritten codecs with collections must implement this method and pass
    /// the budget through to their inner decoder.
    #[cfg(feature = "postcard")]
    fn decode_postcard_with_limits(
        bytes: &[u8],
        _limits: crate::PostcardLimits,
    ) -> Result<Self, ComponentCodecError> {
        Self::decode_postcard(bytes)
    }

    /// Visits the stable references in a decoded component without building an authored value.
    /// A handwritten Postcard codec with reference fields must implement this method.
    #[cfg(feature = "postcard")]
    fn visit_postcard_references(
        &self,
        _visit: &mut dyn FnMut(crate::PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        Err(ComponentCodecError::PostcardUnavailable)
    }
}

type PreparedFieldWrite<T> = Option<PreparedValueWrite<T>>;

/// An already validated value change that can be committed without decoding again.
#[doc(hidden)]
pub type PreparedValueWrite<T> = Box<dyn FnOnce(&mut T)>;

// Commit to the candidate only after the native codec has prepared its write.
#[inline(never)]
fn stage_native_field(
    native: &dyn crate::descriptors::EncodeField,
    nested: bool,
    path: &ComponentFieldPath,
    value: ComponentValue,
    field: &ComponentFieldSchema,
    staged: Option<&ComponentValue>,
) -> Result<Option<(ComponentValue, ComponentFieldPath)>, ComponentCodecError> {
    ensure_editable(field, field.path())?;
    check_optional_nesting(nested)?;
    field.shape().path_kind(path.segments())?;
    let previous = match staged {
        None => None,
        Some(root) if field.path().is_empty() => Some(root),
        Some(ComponentValue::Map(fields)) => fields.get(field.id().as_str()),
        Some(_) => {
            return Err(ComponentCodecError::Message(
                "invalid staged field values".into(),
            ));
        }
    };
    let mut encoded = match previous {
        Some(value) => Cow::Borrowed(value),
        None => Cow::Owned(native.encode_field()?),
    };
    let resolved = encoded.resolve_field_write(path, field.shape())?;
    if !stage_path(&mut encoded, &resolved, value)? {
        return Ok(None);
    }
    validate_field_value(field, &encoded)?;
    Ok(Some((encoded.into_owned(), resolved)))
}

pub(crate) fn stage_component_field(
    encoded: &mut ComponentValue,
    schema: &TypeSchema,
    path: &ComponentFieldPath,
    value: ComponentValue,
) -> Result<bool, ComponentCodecError> {
    let field = schema
        .field_at_path(path)
        .ok_or_else(|| ComponentCodecError::missing_field(path.to_string()))?;
    ensure_editable(field, path)?;
    let resolved = encoded.resolve_replace_path(path, schema)?;
    stage_resolved_component_field(encoded, field, &resolved, value)
}

pub(crate) fn stage_resolved_component_field(
    encoded: &mut ComponentValue,
    field: &ComponentFieldSchema,
    resolved: &ComponentFieldPath,
    value: ComponentValue,
) -> Result<bool, ComponentCodecError> {
    if same_representation(encoded.path_value(resolved)?.as_ref(), &value) {
        return Ok(false);
    }
    let previous = encoded.replace_path(resolved, value)?;
    if let Err(error) = encoded
        .get_path(field.path())
        .map_err(ComponentCodecError::from)
        .and_then(|updated| validate_field_value(field, updated))
    {
        encoded.replace_path(resolved, previous)?;
        return Err(error);
    }
    Ok(true)
}

fn stage_path(
    encoded: &mut Cow<'_, ComponentValue>,
    path: &ComponentFieldPath,
    value: ComponentValue,
) -> Result<bool, ComponentCodecError> {
    if same_representation(encoded.path_value(path)?.as_ref(), &value) {
        return Ok(false);
    }
    if path.is_empty() {
        *encoded = Cow::Owned(value);
    } else {
        encoded.to_mut().replace_path(path, value)?;
    }
    Ok(true)
}

/// Compares recursive authored values using the exact bit pattern of every float.
#[must_use]
pub fn same_representation(left: &ComponentValue, right: &ComponentValue) -> bool {
    use ComponentValue as Value;

    // Keep write elision consistent with the bit patterns used in schema fingerprints.
    match (left, right) {
        (Value::F64(left), Value::F64(right)) => left.get().to_bits() == right.get().to_bits(),
        (Value::PackedF32(left), Value::PackedF32(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.to_bits() == right.to_bits())
        }
        (Value::List(left), Value::List(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_representation(left, right))
        }
        (Value::Map(left), Value::Map(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|((left_key, left), (right_key, right))| {
                        left_key == right_key && same_representation(left, right)
                    })
        }
        _ => left == right,
    }
}

/// A typed, ECS-independent value with an authored shape and value codec.
pub trait SchemaValue: Sized + 'static {
    /// Whether this codec's actual recursive shape declares any asset reference leaves.
    const HAS_ASSET_REFERENCES: bool = false;
    const EDITOR_HINT: Option<ComponentFieldEditorHint> = None;
    const IS_OPTION: bool = false;
    const HAS_NESTED_OPTION: bool = false;

    fn default_value() -> Option<ComponentValue> {
        None
    }

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError>;

    #[doc(hidden)]
    fn cached_value_shape()
    -> Result<Cow<'static, crate::schema::ValidatedShape>, ComponentCodecError> {
        crate::schema::ValidatedShape::new(Self::value_shape()?).map(Cow::Owned)
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError>;

    /// Decodes cells supplied in declaration order. Derived records decode borrowed cells directly.
    #[doc(hidden)]
    fn decode_record<'a>(
        schema: &ComponentRecordSchema,
        cell: impl Fn(usize) -> Option<ComponentValueRef<'a>>,
        field: &str,
    ) -> Result<Self, ComponentCodecError> {
        let value = schema.materialize(&cell);
        Self::decode((&value).into(), field)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError>;

    /// Writes one complete typed value with no component framing.
    #[cfg(feature = "postcard")]
    fn encode_value_postcard(&self) -> Result<Vec<u8>, ComponentCodecError>
    where
        Self: crate::PostcardField,
    {
        let mut bytes = Vec::new();
        crate::binary::write_postcard_field(&mut bytes, self, "<root>")?;
        Ok(bytes)
    }

    /// Reads one complete typed value and rejects trailing bytes.
    #[cfg(feature = "postcard")]
    fn decode_value_postcard(mut bytes: &[u8]) -> Result<Self, ComponentCodecError>
    where
        Self: crate::PostcardField,
    {
        let value = crate::binary::read_postcard_field(&mut bytes, "<root>")?;
        crate::binary::finish_postcard(bytes)?;
        Ok(value)
    }

    /// Prepares a native write from the complete, validated value after the edit.
    /// Aggregate codecs delegate to the addressed child to preserve their other native fields.
    #[doc(hidden)]
    fn prepare_update_path(
        value: &ComponentValue,
        _path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        let value = self.encode()?;
        if depth == path.segments().len() {
            Ok(value)
        } else {
            let relative = ComponentFieldPath::new(path.segments()[depth..].iter().cloned());
            Ok(value.read_path(&relative)?)
        }
    }
}

#[doc(hidden)]
pub trait BitmaskStorage: Sized {
    const MAX_BITS: u8;

    fn bits(&self) -> u64;
    fn from_bits(bits: u64) -> Option<Self>;
}

macro_rules! bitmask_storage {
    ($($storage:ty),+ $(,)?) => {$ (
        impl BitmaskStorage for $storage {
            const MAX_BITS: u8 = <$storage>::BITS as u8;

            fn bits(&self) -> u64 {
                u64::from(*self)
            }

            fn from_bits(bits: u64) -> Option<Self> {
                Self::try_from(bits).ok()
            }
        }
    )+};
}

bitmask_storage!(u8, u16, u32, u64);

impl BitmaskStorage for RenderLayerMask {
    const MAX_BITS: u8 = 64;

    fn bits(&self) -> u64 {
        (*self).bits()
    }

    fn from_bits(bits: u64) -> Option<Self> {
        Some(Self::from_bits(bits))
    }
}

#[doc(hidden)]
pub fn validate_bitmask(bits: u8, value: u64) -> Result<(), ComponentCodecError> {
    crate::schema::validate_mask(bits, value).map_err(|kind| crate::ComponentShapeError {
        path: ComponentFieldPath::empty(),
        kind,
    })?;
    Ok(())
}

#[doc(hidden)]
pub fn decode_record_member<T: SchemaValue>(
    value: ComponentValueRef<'_>,
    member: &crate::ComponentShapeMember,
) -> Result<T, ComponentCodecError> {
    decode_record_cell(value.get(&member.name), member)
}

#[doc(hidden)]
pub fn decode_record_cell<T: SchemaValue>(
    value: Option<ComponentValueRef<'_>>,
    member: &crate::ComponentShapeMember,
) -> Result<T, ComponentCodecError> {
    check_optional_nesting(T::HAS_NESTED_OPTION)?;
    let cell = member
        .resolve_cell(value)
        .ok_or_else(|| ComponentCodecError::missing_field(&member.name))?;
    T::decode(cell, &member.name)
}

impl crate::ComponentShapeMember {
    /// Apply the reflected default to an absent record cell. An explicit null
    /// remains a value, distinct from a missing cell.
    #[must_use]
    pub fn resolve_cell<'a>(
        &'a self,
        value: Option<ComponentValueRef<'a>>,
    ) -> Option<ComponentValueRef<'a>> {
        value.or_else(|| self.default_value.as_ref().map(Into::into))
    }
}

/// Numeric primitives supported by the derive's scalar range literals.
#[doc(hidden)]
pub trait PersistentNumericField: SchemaValue + Copy {
    fn numeric_interval(
        min: Option<crate::ComponentNumericBound<Self>>,
        max: Option<crate::ComponentNumericBound<Self>>,
    ) -> Result<crate::ComponentNumericInterval, crate::ComponentValueError>;
}

fn map_bound<T, U>(
    bound: Option<crate::ComponentNumericBound<T>>,
    convert: impl FnOnce(T) -> Result<U, crate::ComponentValueError>,
) -> Result<Option<crate::ComponentNumericBound<U>>, crate::ComponentValueError> {
    use crate::ComponentNumericBound::{Excluded, Included};
    match bound {
        Some(Included(value)) => convert(value).map(Included).map(Some),
        Some(Excluded(value)) => convert(value).map(Excluded).map(Some),
        None => Ok(None),
    }
}

macro_rules! numeric_interval_codec {
    ($variant:ident, $convert:expr; $($ty:ty),+ $(,)?) => {$(
        impl PersistentNumericField for $ty {
            fn numeric_interval(
                min: Option<crate::ComponentNumericBound<Self>>,
                max: Option<crate::ComponentNumericBound<Self>>,
            ) -> Result<crate::ComponentNumericInterval, crate::ComponentValueError> {
                Ok(crate::ComponentNumericInterval::$variant {
                    min: map_bound(min, $convert)?,
                    max: map_bound(max, $convert)?,
                })
            }
        }
    )+};
}

numeric_interval_codec!(I64, |value| Ok(i64::from(value)); i8, i16, i32);
numeric_interval_codec!(I64, Ok; i64);
numeric_interval_codec!(U64, |value| Ok(u64::from(value)); u8, u16, u32);
numeric_interval_codec!(U64, Ok; u64);
numeric_interval_codec!(F64, |value| crate::ComponentFloat::new(f64::from(value)); f32);
numeric_interval_codec!(F64, crate::ComponentFloat::new; f64);

#[doc(hidden)]
pub fn decode_persistent_field<T>(
    value: ComponentValueRef<'_>,
    field: &ComponentFieldSchema,
) -> Result<T, ComponentCodecError>
where
    T: SchemaValue,
{
    check_optional_nesting(T::HAS_NESTED_OPTION)?;
    T::decode(persistent_value(value, field)?, field.id().as_str())
}

#[inline(never)]
fn persistent_value<'a>(
    value: ComponentValueRef<'a>,
    field: &'a ComponentFieldSchema,
) -> Result<ComponentValueRef<'a>, ComponentCodecError> {
    let id = field.id().as_str();
    if let Some(value) = value.get(id) {
        return Ok(value);
    }
    let default = field
        .default_value()
        .ok_or_else(|| ComponentCodecError::missing_field(id))?;
    validate_field_value(field, default)?;
    Ok(default.into())
}

#[doc(hidden)]
pub fn encode_persistent_field<T>(value: &T) -> Result<ComponentValue, ComponentCodecError>
where
    T: SchemaValue,
{
    check_optional_nesting(T::HAS_NESTED_OPTION)?;
    value.encode()
}

#[doc(hidden)]
pub fn read_persistent_field<T: SchemaValue>(
    value: &T,
    path: &ComponentFieldPath,
) -> Result<ComponentValue, ComponentCodecError> {
    check_optional_nesting(T::HAS_NESTED_OPTION)?;
    let cached = T::cached_value_shape()?;
    let shape = cached.shape();
    shape.path_kind(path.segments())?;
    if path
        .segments()
        .iter()
        .any(|segment| matches!(segment, ComponentFieldPathSegment::Key(_)))
    {
        let resolved = value.encode()?.resolve_path_with_shape(path, shape)?;
        return value.read_path(&resolved, 0);
    }
    value.read_path(path, 0)
}

fn check_optional_nesting(nested: bool) -> Result<(), ComponentCodecError> {
    if nested {
        return Err(ComponentCodecError::Message(
            "nested Option is not supported in reflected fields".into(),
        ));
    }
    Ok(())
}

#[doc(hidden)]
pub fn update_schema_field<T: SchemaValue>(
    native: &mut T,
    path: &ComponentFieldPath,
    value: ComponentValue,
    field: &ComponentFieldSchema,
) -> Result<(), ComponentCodecError> {
    let (value, resolved) = updated_value(native, T::HAS_NESTED_OPTION, path, value, field)?;
    T::prepare_update_path(&value, resolved.segments(), field.id().as_str())?(native);
    Ok(())
}

#[inline(never)]
fn updated_value(
    native: &dyn crate::descriptors::EncodeField,
    nested: bool,
    path: &ComponentFieldPath,
    value: ComponentValue,
    field: &ComponentFieldSchema,
) -> Result<(ComponentValue, ComponentFieldPath), ComponentCodecError> {
    ensure_editable(field, field.path())?;
    check_optional_nesting(nested)?;
    field.shape().path_kind(path.segments())?;
    let (value, resolved) = if path.is_empty() {
        (value, path.clone())
    } else {
        let mut current = native.encode_field()?;
        let resolved = current.resolve_field_write(path, field.shape())?;
        current.replace_path(&resolved, value)?;
        (current, resolved)
    };
    validate_field_value(field, &value)?;
    Ok((value, resolved))
}

pub(crate) fn validate_field_value(
    field: &ComponentFieldSchema,
    value: &ComponentValue,
) -> Result<(), ComponentCodecError> {
    field
        .validate_value(value)
        .map_err(|error| ComponentCodecError::invalid_field(field.id().as_str(), error.to_string()))
}

fn ensure_editable(
    field: &ComponentFieldSchema,
    path: &ComponentFieldPath,
) -> Result<(), ComponentCodecError> {
    if field.is_read_only() {
        let field = if path.is_empty() { field.path() } else { path };
        return Err(ComponentCodecError::ReadOnlyField {
            field: field.to_string(),
        });
    }
    Ok(())
}

#[doc(hidden)]
pub fn split_field_path(
    path: &ComponentFieldPath,
) -> Result<(&str, ComponentFieldPath), ComponentCodecError> {
    use crate::ComponentFieldPathSegment;
    match path.segments().split_first() {
        Some((ComponentFieldPathSegment::Field(id), rest)) => {
            Ok((id, ComponentFieldPath::new(rest.iter().cloned())))
        }
        None => Err(ComponentFieldPathError::EmptyPath.into()),
        Some(_) => Err(ComponentFieldPathError::ExpectedMap {
            path: ComponentFieldPath::empty(),
        }
        .into()),
    }
}

impl SchemaValue for bool {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::Bool))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_bool()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "bool"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::Bool(*self))
    }
}

impl SchemaValue for String {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::String))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "string"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::String(self.clone()))
    }
}

macro_rules! narrow_integer_codec {
    ($ty:ty, $kind:ident, $getter:ident, $wire:ty, $domain:ident) => {
        impl SchemaValue for $ty {
            const HAS_ASSET_REFERENCES: bool = false;

            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                Ok(ComponentValueShape::scalar(ComponentValueKind::$kind)
                    .with_numeric_domain(ComponentNumericDomain::$domain))
            }

            fn decode(
                value: ComponentValueRef<'_>,
                field: &str,
            ) -> Result<Self, ComponentCodecError> {
                value
                    .$getter()
                    .and_then(|value| Self::try_from(value).ok())
                    .ok_or_else(|| ComponentCodecError::invalid_field(field, stringify!($ty)))
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                Ok(ComponentValue::$kind(<$wire>::from(*self)))
            }
        }
    };
}

narrow_integer_codec!(i8, I64, as_i64, i64, I8);
narrow_integer_codec!(i16, I64, as_i64, i64, I16);
narrow_integer_codec!(i32, I64, as_i64, i64, I32);
narrow_integer_codec!(u8, U64, as_u64, u64, U8);
narrow_integer_codec!(u16, U64, as_u64, u64, U16);
narrow_integer_codec!(u32, U64, as_u64, u64, U32);

impl SchemaValue for f32 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::F64)
            .with_numeric_domain(ComponentNumericDomain::F32))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_f64()
            .filter(|number| (f64::from(f32::MIN)..=f64::from(f32::MAX)).contains(number))
            .map(|number| number as f32)
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "finite f32"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::f64(f64::from(*self))?)
    }
}

impl SchemaValue for f64 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::F64))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_f64()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "finite f64"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::f64(*self)?)
    }
}

impl SchemaValue for i64 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::I64))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_i64()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "i64"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::I64(*self))
    }
}

impl SchemaValue for u64 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::U64))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_u64()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "u64"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::U64(*self))
    }
}

impl SchemaValue for CollisionLayerMask {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::bitmask_with_registry(
            32,
            "collision_layers",
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let raw = u64::decode(value, field)?;
        validate_bitmask(32, raw)?;
        Ok(Self(raw as u32))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::U64(u64::from(self.0)))
    }
}

impl SchemaValue for InputSeatId {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        u32::value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        u32::decode(value, field).map(Self::new)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.get().encode()
    }
}

impl SchemaValue for RenderLayerMask {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::bitmask_with_registry(
            Self::MAX_LAYERS,
            "render_layers",
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        u64::decode(value, field).map(Self::from_bits)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::U64(self.bits()))
    }
}

macro_rules! set_codec {
    ($($item:ty),+ $(,)?) => {$(
        impl SchemaValue for BTreeSet<$item> {
            const HAS_ASSET_REFERENCES: bool = <$item>::HAS_ASSET_REFERENCES;

            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                Ok(ComponentValueShape::set(<$item>::value_shape()?))
            }

            fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
                Self::value_shape()?.validate_value(value)?;
                let items = value.as_list().ok_or_else(|| ComponentCodecError::invalid_field(field, "set"))?;
                items.iter().map(|value| <$item>::decode(value, field)).collect()
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                self.iter().map(SchemaValue::encode).collect::<Result<Vec<_>, _>>().map(ComponentValue::List)
            }
        }
    )+};
}

set_codec!(
    String,
    u32,
    u64,
    i32,
    i64,
    bool,
    EntityUuid,
    AssetId,
    AssetProductRef
);

impl SchemaValue for Color {
    const HAS_ASSET_REFERENCES: bool = false;
    const EDITOR_HINT: Option<ComponentFieldEditorHint> =
        Some(ComponentFieldEditorHint::LinearRgba);

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::record(["r", "g", "b", "a"].map(
            |channel| {
                (
                    channel.to_owned(),
                    ComponentValueShape::scalar(ComponentValueKind::F64)
                        .with_numeric_domain(ComponentNumericDomain::F32),
                )
            },
        )))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        if value.as_map().is_none_or(|members| members.len() != 4) {
            return Err(ComponentCodecError::invalid_field(
                field,
                "a closed r/g/b/a record of finite linear f32 values",
            ));
        }
        Ok(Self::rgba(
            decode_f32_component(value, field, "r")?,
            decode_f32_component(value, field, "g")?,
            decode_f32_component(value, field, "b")?,
            decode_f32_component(value, field, "a")?,
        ))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("r", self.r.encode()?),
            ("g", self.g.encode()?),
            ("b", self.b.encode()?),
            ("a", self.a.encode()?),
        ]))
    }
}

impl SchemaValue for LinearRgb {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        let channel = f32::value_shape()?;
        Ok(ComponentValueShape::record(
            ["r", "g", "b"].map(|name| (name.to_owned(), channel.clone())),
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        if value.as_map().is_none_or(|members| members.len() != 3) {
            return Err(ComponentCodecError::invalid_field(
                field,
                "a linear RGB record",
            ));
        }
        Ok(Self::new(
            decode_f32_component(value, field, "r")?,
            decode_f32_component(value, field, "g")?,
            decode_f32_component(value, field, "b")?,
        ))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("r", self.r.encode()?),
            ("g", self.g.encode()?),
            ("b", self.b.encode()?),
        ]))
    }
}

impl SchemaValue for EntityUuid {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::EntityRef)
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_entity_reference()
            .copied()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "entity reference"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::EntityReference(*self))
    }
}

impl SchemaValue for AssetId {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::stable_asset_ref(
            AssetReferenceDemand::Immediate,
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_asset_reference()
            .copied()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "stable asset UUID"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::AssetReference(*self))
    }
}

impl SchemaValue for AssetRef {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::asset_ref(
            AssetReferenceDemand::Immediate,
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        crate::decode_asset_reference_value(value)
            .map_err(|_| ComponentCodecError::invalid_field(field, "canonical asset reference"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        crate::encode_asset_reference_value(self)
    }
}

impl SchemaValue for AssetProductRef {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::AssetProductRef {
            demand: AssetReferenceDemand::Immediate,
        })
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        crate::schema::asset_product(value)
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "stable asset product"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        if self.is_primary() {
            self.source_id().encode()
        } else {
            AssetRef::Product(*self).encode()
        }
    }
}

impl<T: SchemaValue> SchemaValue for Vec<T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const HAS_NESTED_OPTION: bool = T::HAS_NESTED_OPTION;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::list(T::value_shape()?))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let Some(items) = value.as_list() else {
            return Err(ComponentCodecError::invalid_field(field, "list"));
        };
        items
            .iter()
            .enumerate()
            .map(|(index, item)| T::decode(item, &format!("{field}[{index}]")))
            .collect()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.iter()
            .map(SchemaValue::encode)
            .collect::<Result<Vec<_>, _>>()
            .map(ComponentValue::List)
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        if let [ComponentFieldPathSegment::Index(index), rest @ ..] = path {
            let index = *index as usize;
            let ComponentValue::List(items) = value else {
                return Err(ComponentCodecError::invalid_field(field, "list"));
            };
            let Some(item) = items.get(index) else {
                return Err(ComponentCodecError::missing_field(field));
            };
            let update = T::prepare_update_path(item, rest, field)?;
            return Ok(Box::new(move |target| update(&mut target[index])));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match path.segments().get(depth) {
            None => self.encode(),
            Some(ComponentFieldPathSegment::Index(index)) => self
                .get(*index as usize)
                .ok_or_else(|| ComponentFieldPathError::IndexOutOfBounds {
                    path: ComponentFieldPath::new(path.segments()[..=depth].iter().cloned()),
                    index: *index,
                    len: self.len(),
                })?
                .read_path(path, depth + 1),
            Some(ComponentFieldPathSegment::Key(_)) => {
                Err(ComponentFieldPathError::KeyRequiresSchema {
                    path: ComponentFieldPath::new(path.segments()[..=depth].iter().cloned()),
                }
                .into())
            }
            Some(_) => Err(ComponentFieldPathError::ExpectedList {
                path: ComponentFieldPath::new(path.segments()[..depth].iter().cloned()),
            }
            .into()),
        }
    }
}

impl<T: SchemaValue> SchemaValue for BTreeMap<String, T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const HAS_NESTED_OPTION: bool = T::HAS_NESTED_OPTION;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::map(T::value_shape()?))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let Some(entries) = value.as_map() else {
            return Err(ComponentCodecError::invalid_field(field, "string-key map"));
        };
        entries
            .iter()
            .map(|(key, entry)| {
                T::decode(entry, &format!("{field}[{key:?}]"))
                    .map(|decoded| (key.to_owned(), decoded))
            })
            .collect()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.iter()
            .map(|(key, entry)| entry.encode().map(|encoded| (key.clone(), encoded)))
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map(ComponentValue::Map)
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        if let [ComponentFieldPathSegment::Field(key), rest @ ..] = path {
            let entry = value
                .get(key)
                .ok_or_else(|| ComponentCodecError::missing_field(key))?;
            let update = T::prepare_update_path(entry, rest, key)?;
            let key = key.clone();
            return Ok(Box::new(move |target| {
                update(target.get_mut(&key).expect("prepared map entry"))
            }));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        if depth == path.segments().len() {
            return self.encode();
        }
        read_map_entry(self, path, depth)?.read_path(path, depth + 1)
    }
}

impl SchemaValue for BTreeMap<String, ComponentValue> {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::dynamic_map())
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let ComponentValue::Map(values) = value.as_value() else {
            return Err(ComponentCodecError::invalid_field(field, "dynamic map"));
        };
        validate_dynamic_map(values, 0)
            .map_err(|error| ComponentCodecError::invalid_field(field, error.to_string()))?;
        Ok(values.clone())
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        validate_dynamic_map(self, 0)
            .map_err(|error| ComponentCodecError::Message(error.to_string()))?;
        Ok(ComponentValue::Map(self.clone()))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        let segments = path.segments();
        let shape_error =
            |error: crate::ComponentShapeError| ComponentCodecError::Message(error.to_string());
        if depth == segments.len() {
            validate_dynamic_map(self, depth).map_err(shape_error)?;
            return Ok(ComponentValue::Map(self.clone()));
        }
        let entry = read_map_entry(self, path, depth)?;
        let relative = ComponentFieldPath::new(segments[depth + 1..].iter().cloned());
        let value = entry.path_value(&relative)?;
        let value_depth = segments.len() - usize::from(matches!(value, std::borrow::Cow::Owned(_)));
        value.validate_at_depth(value_depth).map_err(shape_error)?;
        Ok(value.into_owned())
    }
}

fn read_map_entry<'a, T>(
    map: &'a BTreeMap<String, T>,
    path: &ComponentFieldPath,
    depth: usize,
) -> Result<&'a T, ComponentFieldPathError> {
    let segments = path.segments();
    let ComponentFieldPathSegment::Field(key) = &segments[depth] else {
        return Err(ComponentFieldPathError::ExpectedMap {
            path: ComponentFieldPath::new(segments[..depth].iter().cloned()),
        });
    };
    map.get(key)
        .ok_or_else(|| ComponentFieldPathError::MissingField {
            path: ComponentFieldPath::new(segments[..=depth].iter().cloned()),
            field: key.clone(),
        })
}

impl<T: SchemaValue> SchemaValue for Option<T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const IS_OPTION: bool = true;
    const HAS_NESTED_OPTION: bool = T::IS_OPTION || T::HAS_NESTED_OPTION;

    fn default_value() -> Option<ComponentValue> {
        Some(ComponentValue::Null)
    }

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::Optional {
            value: Box::new(T::value_shape()?),
        })
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        match value.kind() {
            ComponentValueKind::Null => Ok(None),
            _ => T::decode(value, field).map(Some),
        }
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        match self {
            None => Ok(ComponentValue::Null),
            Some(value) => value.encode(),
        }
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        if !path.is_empty() {
            let update = T::prepare_update_path(value, path, field)?;
            return Ok(Box::new(move |target| {
                update(target.as_mut().expect("prepared optional value"))
            }));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match self {
            Some(value) => value.read_path(path, depth),
            None => {
                let relative = ComponentFieldPath::new(path.segments()[depth..].iter().cloned());
                Ok(ComponentValue::Null.read_path(&relative)?)
            }
        }
    }
}

macro_rules! packed_codec {
    ($kind:ident, $is_valid:expr) => {
        impl SchemaValue for $kind {
            const HAS_ASSET_REFERENCES: bool = false;

            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                Ok(ComponentValueShape::scalar(ComponentValueKind::$kind))
            }

            fn decode(
                value: ComponentValueRef<'_>,
                field: &str,
            ) -> Result<Self, ComponentCodecError> {
                match value.as_value() {
                    ComponentValue::$kind(values) if ($is_valid)(values.as_slice()) => {
                        Ok(Self(values.clone()))
                    }
                    _ => Err(ComponentCodecError::invalid_field(field, stringify!($kind))),
                }
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                if !($is_valid)(self.0.as_slice()) {
                    return Err(ComponentValueError::NonFiniteFloat.into());
                }
                Ok(ComponentValue::$kind(self.0.clone()))
            }
        }
    };
}

packed_codec!(PackedU16, |_| true);
packed_codec!(PackedU32, |_| true);
packed_codec!(PackedI32, |_| true);
packed_codec!(PackedF32, |values: &[f32]| values
    .iter()
    .all(|value| value.is_finite()));
packed_codec!(Bytes, |_| true);

fn decode_f32_component(
    value: ComponentValueRef<'_>,
    field: &str,
    axis: &str,
) -> Result<f32, ComponentCodecError> {
    <f32 as SchemaValue>::decode(
        value
            .field(axis)
            .map_err(|_| ComponentCodecError::missing_field(format!("{field}.{axis}")))?,
        axis,
    )
    .map_err(|_| ComponentCodecError::invalid_field(format!("{field}.{axis}"), "finite f32"))
}
