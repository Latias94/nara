use nara_ecs::Component;
#[cfg(feature = "schema")]
use nara_reflect::{
    ComponentCodecError, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
    ComponentSchemaVersion, ComponentTypeId, ComponentValue, ComponentValueKind, ComponentValueRef,
    Schema, TypeSchema, validate_component_value,
};

/// A human-readable label for an entity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Component)]
pub struct Name(pub String);

impl Name {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(feature = "schema")]
impl Schema for Name {
    const COMPONENT_ID: &'static str = "nara.Name";

    fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
        Ok(TypeSchema::new(
            ComponentTypeId::new(Self::COMPONENT_ID),
            "Name",
            ComponentSchemaVersion::ONE,
        )
        .with_postcard_codec()
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("value"),
            "Value",
            ComponentFieldPath::from_fields(["value"]),
            ComponentValueKind::String,
        )]))
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        validate_component_value(&Self::type_schema()?, value)?;
        value
            .field("value")?
            .as_str()
            .map(Self::new)
            .ok_or_else(|| ComponentCodecError::invalid_field("value", "string"))
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([(
            "value",
            ComponentValue::String(self.0.clone()),
        )]))
    }

    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
            let mut bytes = Vec::new();
            nara_reflect::__macro_support::write_postcard_field(&mut bytes, &self.0, "value")?;
            Ok(bytes)
        }

        fn decode_postcard(mut bytes: &[u8]) -> Result<Self, ComponentCodecError> {
            let value = nara_reflect::__macro_support::read_postcard_field(&mut bytes, "value")?;
            nara_reflect::__macro_support::finish_postcard(bytes)?;
            Ok(Self(value))
        }
    }
}
