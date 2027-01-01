//! Native component and field codecs.

mod collections;
mod math;
mod primitives;

use crate::{
    ComponentCodecError, ComponentFieldEditorHint, ComponentFieldPath, ComponentFieldPathError,
    ComponentFieldPathSegment, ComponentFieldSchema, ComponentRecordSchema, ComponentValue,
    ComponentValueRef, ComponentValueShape, TypeSchema, validate_component_value,
};
use nara_core::RenderLayerMask;
use std::{borrow::Cow, collections::BTreeMap};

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
