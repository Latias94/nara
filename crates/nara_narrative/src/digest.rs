//! Canonical 32-byte BLAKE3 content digest with `SchemaValue` and optional `serde`/`postcard` support.

use std::fmt;

use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueKind, ComponentValueRef,
    ComponentValueShape, SchemaValue,
};

/// Canonical 32-byte BLAKE3 content digest of a cooked narrative asset or simulation snapshot.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct ContentDigest(pub [u8; 32]);

impl ContentDigest {
    /// All-zero sentinel digest.
    pub const ZERO: Self = Self([0; 32]);

    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Computes the canonical BLAKE3 digest of `bytes`.
    #[must_use]
    pub fn blake3(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }
}

impl From<[u8; 32]> for ContentDigest {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl From<ContentDigest> for [u8; 32] {
    fn from(digest: ContentDigest) -> Self {
        digest.0
    }
}

impl fmt::Display for ContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ContentDigest({self})")
    }
}

impl SchemaValue for ContentDigest {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::Bytes))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::Bytes(self.0.to_vec()))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        match value.as_value() {
            ComponentValue::Bytes(bytes) => {
                let array: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                    ComponentCodecError::invalid_field(field, "32-byte ContentDigest")
                })?;
                Ok(Self(array))
            }
            _ => Err(ComponentCodecError::invalid_field(
                field,
                "32-byte ContentDigest",
            )),
        }
    }
}

nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for ContentDigest {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(
            &self,
            serializer: S,
            _depth: usize,
            _budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<S::Ok, S::Error> {
            serializer.serialize_bytes(&self.0)
        }

        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(
            deserializer: D,
            _depth: usize,
            _budget: &mut nara_reflect::PostcardElementBudget,
        ) -> Result<Self, D::Error> {
            use nara_reflect::__macro_support::postcard_serde::Deserialize as _;
            let bytes = <&[u8]>::deserialize(deserializer)?;
            let array: [u8; 32] = bytes.try_into().map_err(|_| {
                nara_reflect::__macro_support::postcard_serde::de::Error::custom(
                    "expected 32-byte ContentDigest",
                )
            })?;
            Ok(Self(array))
        }
    }
}
