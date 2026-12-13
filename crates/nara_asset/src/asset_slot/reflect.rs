use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, SchemaValue,
};

use super::{Asset, AssetProductRef, AssetSlot};

impl<T: Asset> SchemaValue for AssetSlot<T> {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        AssetProductRef::value_shape()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.product_ref()
            .ok_or_else(|| {
                ComponentCodecError::invalid_field("asset", "an authored product reference")
            })?
            .encode()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        AssetProductRef::decode(value, field).map(Self::Product)
    }
}

nara_reflect::__schema_postcard_methods! {
    impl<T: Asset> nara_reflect::PostcardField for AssetSlot<T> {
        const HAS_REFERENCES: bool = true;

        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(
            &self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<S::Ok, S::Error> {
            let product = self.product_ref().ok_or_else(|| {
                nara_reflect::__macro_support::postcard_serde::ser::Error::custom("expected an authored product reference")
            })?;
            nara_reflect::PostcardField::write(&product, serializer, depth, budget)
        }

        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(
            deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<Self, D::Error> {
            <AssetProductRef as nara_reflect::PostcardField>::read(deserializer, depth, budget).map(Self::Product)
        }

        fn visit_references(
            &self, visit: &mut dyn FnMut(nara_reflect::PostcardReference),
        ) -> Result<(), ComponentCodecError> {
            let product = self.product_ref().ok_or_else(|| {
                ComponentCodecError::invalid_field("asset", "an authored product reference")
            })?;
            nara_reflect::PostcardField::visit_references(&product, visit)
        }
    }
}
