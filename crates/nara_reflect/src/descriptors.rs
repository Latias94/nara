//! Shared constructors for derive output. Only field shapes, defaults and native
//! codecs need to know the Rust field types.

use std::{borrow::Cow, collections::BTreeMap, sync::OnceLock};

use crate::{
    ComponentCapability, ComponentCodecError, ComponentFieldEditorHint, ComponentFieldId,
    ComponentFieldPath, ComponentFieldSchema, ComponentSchemaVersion, ComponentShapeMember,
    ComponentTypeId, ComponentValue, ComponentValueShape, SchemaValue, TypeSchema,
};

type CodecResult<T> = Result<T, ComponentCodecError>;

#[inline(never)]
pub fn cached_schema(
    cache: &'static OnceLock<TypeSchema>,
    build: fn() -> CodecResult<TypeSchema>,
) -> CodecResult<Cow<'static, TypeSchema>> {
    cached_metadata(cache, build)
}

pub fn cached_metadata<T: Clone>(
    cache: &'static OnceLock<T>,
    build: fn() -> CodecResult<T>,
) -> CodecResult<Cow<'static, T>> {
    // Defaults can reenter this codec. Publish only after construction succeeds.
    if let Some(schema) = cache.get() {
        return Ok(Cow::Borrowed(schema));
    }
    let _ = cache.set(build()?);
    Ok(Cow::Borrowed(
        cache.get().expect("cached schema initialized"),
    ))
}

#[inline(never)]
pub fn component_schema(
    id: &str,
    version: u32,
    alias: &str,
    aliases: &[&str],
    capabilities: &[ComponentCapability],
    tombstones: &[&str],
) -> CodecResult<TypeSchema> {
    let version = ComponentSchemaVersion::new(version)
        .ok_or_else(|| ComponentCodecError::Message("zero schema version".into()))?;
    Ok(TypeSchema::new(ComponentTypeId::new(id), alias, version)
        .with_aliases(aliases.iter().copied())
        .with_postcard_codec()
        .with_capabilities(capabilities.iter().copied())
        .with_field_tombstones(tombstones.iter().copied().map(ComponentFieldId::new)))
}

pub struct FieldDescriptor {
    pub id: &'static str,
    pub alias: &'static str,
    pub aliases: &'static [&'static str],
    pub capabilities: &'static [ComponentCapability],
    pub hint: Option<ComponentFieldEditorHint>,
    pub shape: fn() -> CodecResult<ComponentValueShape>,
    pub metadata: fn(ComponentFieldSchema) -> CodecResult<ComponentFieldSchema>,
}

#[inline(never)]
pub fn component_fields(
    mut schema: TypeSchema,
    fields: &[FieldDescriptor],
    default: &dyn Fn(usize) -> CodecResult<Option<ComponentValue>>,
) -> CodecResult<TypeSchema> {
    schema.fields.reserve(fields.len());
    for (index, desc) in fields.iter().enumerate() {
        let field = ComponentFieldSchema::required(
            ComponentFieldId::new(desc.id),
            desc.alias,
            ComponentFieldPath::from_fields([desc.id]),
            (desc.shape)()?,
        )
        .with_aliases(desc.aliases.iter().copied())
        .with_capabilities(desc.capabilities.iter().copied())
        .with_reference_capabilities()
        .with_editor_hint(desc.hint);
        let mut field = (desc.metadata)(field)?;
        field.default_value = default(index)?;
        schema.fields.push(field);
    }
    Ok(schema)
}

pub struct MemberDescriptor {
    pub id: &'static str,
    pub shape: fn() -> CodecResult<ComponentValueShape>,
    pub default: fn() -> CodecResult<Option<ComponentValue>>,
    pub choices: &'static [&'static str],
}

#[inline(never)]
pub fn record_shape(fields: &[MemberDescriptor]) -> CodecResult<ComponentValueShape> {
    let mut members = Vec::with_capacity(fields.len());
    for field in fields {
        let mut member = ComponentShapeMember::new(field.id, (field.shape)()?)
            .with_id(ComponentFieldId::new(field.id));
        member.default_value = (field.default)()?;
        member.choices = field.choices.iter().copied().map(String::from).collect();
        members.push(member);
    }
    Ok(ComponentValueShape::record_members(members))
}

pub trait EncodeField {
    fn encode_field(&self) -> CodecResult<ComponentValue>;
}

impl<T: SchemaValue> EncodeField for T {
    fn encode_field(&self) -> CodecResult<ComponentValue> {
        crate::authoring::encode_persistent_field(self)
    }
}

#[inline(never)]
pub fn encode_fields(fields: &[(&str, &dyn EncodeField)]) -> CodecResult<ComponentValue> {
    let mut map = BTreeMap::new();
    for &(id, field) in fields {
        map.insert(id.to_owned(), field.encode_field()?);
    }
    Ok(ComponentValue::Map(map))
}
