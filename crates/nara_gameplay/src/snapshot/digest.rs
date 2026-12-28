use crate::CatalogDigest;
use nara_reflect::__macro_support::postcard_serde::{
    Deserialize, Deserializer, Serializer, de::Error,
};
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueKind, ComponentValueRef,
    ComponentValueShape, PostcardElementBudget, PostcardField, SchemaValue,
};

impl SchemaValue for CatalogDigest {
    const HAS_ASSET_REFERENCES: bool = false;
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::Bytes))
    }
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::Bytes(self.0.to_vec()))
    }
    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let invalid = || ComponentCodecError::invalid_field(field, "32-byte CatalogDigest");
        let ComponentValue::Bytes(bytes) = value.as_value() else {
            return Err(invalid());
        };
        Ok(Self(bytes.as_slice().try_into().map_err(|_| invalid())?))
    }
}
impl PostcardField for CatalogDigest {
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
        Ok(Self(bytes.try_into().map_err(|_| {
            D::Error::custom("expected 32-byte CatalogDigest")
        })?))
    }
}
