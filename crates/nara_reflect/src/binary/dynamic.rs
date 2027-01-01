use nara_core::source::AssetProductRef;
use nara_core::{Aabb3d, Ray3d};

use crate::{
    ComponentCodecError, ComponentNumericDomain, ComponentValue, ComponentValueShape, TypeSchema,
    authoring::SchemaValue,
    decode_asset_reference_value,
    schema::{GeometryRecord, record_geometry},
    validate_component_value,
};

use super::{
    PostcardElementBudget, PostcardLimits, PostcardReference, referenced_product,
    visit_postcard_field_references_with_demand, write_postcard_field,
    write_postcard_field_at_depth,
};

impl TypeSchema {
    /// Encodes authored fields in the same order and widths as the native Postcard codec.
    /// Missing fields use their declared defaults. Ray directions are normalized. Asset locators
    /// must identify a product.
    pub fn encode_postcard_value(
        &self,
        value: &ComponentValue,
    ) -> Result<Vec<u8>, ComponentCodecError> {
        self.encode_postcard_value_with_references(value, |_| {})
    }

    /// Encodes a component and visits the references written to its payload, including defaults.
    pub fn encode_postcard_value_with_references(
        &self,
        value: &ComponentValue,
        visit: impl FnMut(PostcardReference),
    ) -> Result<Vec<u8>, ComponentCodecError> {
        self.encode_postcard_value_with_references_and_limits(
            value,
            PostcardLimits::default(),
            visit,
        )
    }

    /// Encodes all fields with one caller-supplied collection budget.
    pub fn encode_postcard_value_with_limits(
        &self,
        value: &ComponentValue,
        limits: PostcardLimits,
    ) -> Result<Vec<u8>, ComponentCodecError> {
        self.encode_postcard_value_with_references_and_limits(value, limits, |_| {})
    }

    /// Visits references in wire order while enforcing a shared collection budget.
    pub fn encode_postcard_value_with_references_and_limits(
        &self,
        value: &ComponentValue,
        limits: PostcardLimits,
        mut visit: impl FnMut(PostcardReference),
    ) -> Result<Vec<u8>, ComponentCodecError> {
        validate_component_value(self, value)?;
        let mut bytes = Vec::new();
        let mut budget = PostcardElementBudget::with_limit(limits.max_elements);
        let absent = ComponentValue::Null;
        for field in self.fields() {
            let name = field.id().as_str();
            let value = match value.get_path(field.path()) {
                Ok(value) => value,
                Err(error) => {
                    let default = field
                        .default_value()
                        .or_else(|| {
                            (!field.is_required()
                                && matches!(field.shape(), ComponentValueShape::Optional { .. }))
                            .then_some(&absent)
                        })
                        .ok_or(error)?;
                    field.validate_value(default).map_err(|error| {
                        ComponentCodecError::invalid_field(name, error.to_string())
                    })?;
                    default
                }
            };
            let depth = field.path().segments().len().saturating_sub(1);
            write_value(
                &mut bytes,
                value,
                field.shape(),
                name,
                depth,
                &mut budget,
                &mut visit,
            )?;
        }
        Ok(bytes)
    }
}

fn write_value(
    bytes: &mut Vec<u8>,
    value: &ComponentValue,
    shape: &ComponentValueShape,
    field: &str,
    depth: usize,
    budget: &mut PostcardElementBudget,
    visit: &mut dyn FnMut(PostcardReference),
) -> Result<(), ComponentCodecError> {
    use ComponentValue as Value;
    use ComponentValueShape as Shape;

    match (shape, value) {
        (Shape::Scalar { numeric_domain, .. }, value) => {
            write_scalar(bytes, value, *numeric_domain, field)?;
        }
        (Shape::EntityRef, Value::EntityReference(id)) => {
            write_postcard_field(bytes, id, field)?;
            visit(PostcardReference::Entity(*id));
        }
        (Shape::StableAssetRef { demand }, Value::AssetReference(id)) => {
            write_postcard_field(bytes, id, field)?;
            visit(PostcardReference::asset(
                AssetProductRef::primary(*id),
                *demand,
            ));
        }
        (Shape::AssetProductRef { demand }, value) => {
            let product = AssetProductRef::decode(value.into(), field)?;
            write_postcard_field(bytes, &product, field)?;
            visit(PostcardReference::asset(product, *demand));
        }
        (Shape::AssetRef { demand }, value) => {
            let reference = decode_asset_reference_value(value).map_err(|_| {
                ComponentCodecError::invalid_field(field, "a canonical asset reference")
            })?;
            let product = referenced_product(&reference, field)?;
            write_postcard_field(bytes, &reference, field)?;
            visit(PostcardReference::asset(product, *demand));
        }
        (Shape::Optional { .. }, Value::Null) => bytes.push(0),
        (Shape::Optional { value: inner }, value) => {
            bytes.push(1);
            write_value(bytes, value, inner, field, depth, budget, visit)?;
        }
        (Shape::Record { members }, value @ Value::Map(values)) => {
            match record_geometry(members) {
                Some(GeometryRecord::Ray3d) => {
                    let ray = Ray3d::decode(value.into(), field)?;
                    return write_postcard_field(bytes, &ray, field);
                }
                Some(GeometryRecord::Aabb3d) => {
                    let bounds = Aabb3d::decode(value.into(), field)?;
                    return write_postcard_field(bytes, &bounds, field);
                }
                None => {}
            }
            for member in members {
                let value = values
                    .get(&member.name)
                    .or(member.default_value.as_ref())
                    .ok_or_else(|| ComponentCodecError::missing_field(&member.name))?;
                write_value(bytes, value, &member.shape, field, depth + 1, budget, visit)?;
            }
        }
        (Shape::Enum { variants }, Value::Map(values)) => {
            if values.len() != 1 {
                return Err(ComponentCodecError::invalid_field(
                    field,
                    "a single-entry externally tagged enum",
                ));
            }
            let (name, value) = values
                .first_key_value()
                .ok_or_else(|| ComponentCodecError::missing_field(field))?;
            let variant = variants
                .iter()
                .find(|variant| variant.name == *name)
                .ok_or_else(|| {
                    ComponentCodecError::invalid_field(field, "a declared enum variant")
                })?;
            write_postcard_field(bytes, &variant.discriminant, field)?;
            if let Some(payload) = &variant.payload {
                write_value(bytes, value, payload, field, depth + 1, budget, visit)?;
            }
        }
        (Shape::Set { item }, Value::List(values)) => {
            write_collection_length(bytes, values.len(), field, budget)?;
            let ordered = crate::sort_set_items(item, values)?;
            for value in ordered {
                write_value(bytes, value, item, field, depth + 1, budget, visit)?;
            }
        }
        (Shape::Bitmask { .. }, Value::U64(value)) => write_postcard_field(bytes, value, field)?,
        (Shape::List { item } | Shape::KeyedList { item, .. }, Value::List(values)) => {
            write_collection_length(bytes, values.len(), field, budget)?;
            for value in values {
                write_value(bytes, value, item, field, depth + 1, budget, visit)?;
            }
        }
        (Shape::Map { value: item }, Value::Map(values)) => {
            write_collection_length(bytes, values.len(), field, budget)?;
            for (name, value) in values {
                write_postcard_field(bytes, name, field)?;
                write_value(bytes, value, item, field, depth + 1, budget, visit)?;
            }
        }
        (Shape::DynamicMap { demand }, Value::Map(values)) => {
            write_postcard_field_at_depth(bytes, values, field, depth, budget)?;
            visit_postcard_field_references_with_demand(values, Some(*demand), visit)?;
        }
        _ => {
            return Err(ComponentCodecError::invalid_field(
                field,
                "a typed Postcard shape",
            ));
        }
    }
    Ok(())
}

fn write_scalar(
    bytes: &mut Vec<u8>,
    value: &ComponentValue,
    domain: Option<ComponentNumericDomain>,
    field: &str,
) -> Result<(), ComponentCodecError> {
    use ComponentNumericDomain as Domain;
    use ComponentValue as Value;

    macro_rules! narrowed_integer {
        ($value:expr, $native:ty) => {{
            let value = <$native>::try_from(*$value)
                .map_err(|_| ComponentCodecError::invalid_field(field, stringify!($native)))?;
            write_postcard_field(bytes, &value, field)
        }};
    }

    match (value, domain) {
        (Value::Null, None) => Ok(()),
        (Value::Bool(value), None) => write_postcard_field(bytes, value, field),
        (Value::String(value), None) => write_postcard_field(bytes, value, field),
        (Value::I64(value), None) => write_postcard_field(bytes, value, field),
        (Value::I64(value), Some(Domain::I8)) => narrowed_integer!(value, i8),
        (Value::I64(value), Some(Domain::I16)) => narrowed_integer!(value, i16),
        (Value::I64(value), Some(Domain::I32)) => narrowed_integer!(value, i32),
        (Value::U64(value), None) => write_postcard_field(bytes, value, field),
        (Value::U64(value), Some(Domain::U8)) => narrowed_integer!(value, u8),
        (Value::U64(value), Some(Domain::U16)) => narrowed_integer!(value, u16),
        (Value::U64(value), Some(Domain::U32)) => narrowed_integer!(value, u32),
        (Value::F64(value), None) => write_postcard_field(bytes, &value.get(), field),
        (Value::F64(value), Some(Domain::F32)) => {
            write_postcard_field(bytes, &(value.get() as f32), field)
        }
        (Value::PackedU16(values), None) => write_packed(bytes, values, field, u16::to_le_bytes),
        (Value::PackedU32(values), None) => write_packed(bytes, values, field, u32::to_le_bytes),
        (Value::PackedI32(values), None) => write_packed(bytes, values, field, i32::to_le_bytes),
        (Value::PackedF32(values), None) => write_packed(bytes, values, field, f32::to_le_bytes),
        (Value::Bytes(values), None) => write_packed(bytes, values, field, u8::to_le_bytes),
        _ => Err(ComponentCodecError::invalid_field(
            field,
            "a typed Postcard scalar",
        )),
    }
}

fn write_collection_length(
    bytes: &mut Vec<u8>,
    length: usize,
    field: &str,
    budget: &mut PostcardElementBudget,
) -> Result<(), ComponentCodecError> {
    budget
        .reserve(length)
        .map_err(|error| error.at_field(field))?;
    write_length(bytes, length, field)
}

fn write_length(
    bytes: &mut Vec<u8>,
    length: usize,
    field: &str,
) -> Result<(), ComponentCodecError> {
    let length = u32::try_from(length)
        .map_err(|_| ComponentCodecError::invalid_field(field, "a 32-bit Postcard length"))?;
    write_postcard_field(bytes, &length, field)
}

fn write_packed<T: bytemuck::Pod, const WIDTH: usize>(
    bytes: &mut Vec<u8>,
    values: &[T],
    field: &str,
    _to_le_bytes: impl Fn(T) -> [u8; WIDTH],
) -> Result<(), ComponentCodecError> {
    write_length(bytes, std::mem::size_of_val(values), field)?;
    #[cfg(target_endian = "little")]
    bytes.extend_from_slice(bytemuck::cast_slice(values));
    #[cfg(target_endian = "big")]
    bytes.extend(values.iter().copied().flat_map(_to_le_bytes));
    Ok(())
}
