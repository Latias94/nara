//! Logical imported product identity, separate from paths, artifacts and runtime handles.

use std::{error::Error, fmt};

use nara_core::AssetId;
use uuid::Uuid;

use crate::StableAssetId;

/// A logical product scoped to one source asset, independent of product kind and display name.
///
/// The primary product is reserved. Auxiliary products use non-nil opaque IDs whose continuity
/// belongs to intrinsic source identity or authored metadata, never generated cache state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImportedProductId(Option<Uuid>);

impl ImportedProductId {
    pub const PRIMARY: Self = Self(None);

    pub fn subproduct(id: Uuid) -> Result<Self, AssetProductIdentityError> {
        if id.is_nil() {
            return Err(AssetProductIdentityError::NilProduct);
        }
        Ok(Self(Some(id)))
    }

    pub fn parse_subproduct(value: &str) -> Result<Self, AssetProductIdentityError> {
        if value.len() != 36 {
            return Err(AssetProductIdentityError::InvalidProductText);
        }
        let id =
            Uuid::parse_str(value).map_err(|_| AssetProductIdentityError::InvalidProductText)?;
        if id.hyphenated().to_string() != value {
            return Err(AssetProductIdentityError::InvalidProductText);
        }
        Self::subproduct(id)
    }

    #[must_use]
    pub const fn as_subproduct(self) -> Option<Uuid> {
        self.0
    }
}

impl fmt::Display for ImportedProductId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => formatter.write_str("primary"),
            Some(id) => fmt::Display::fmt(&id, formatter),
        }
    }
}

/// A complete logical product reference in one composed source-identity universe.
///
/// Paths, package origin, encoded content and mount/residency generations do not participate in
/// equality. This reference neither loads a product nor supplies publication authority.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetProductRef {
    source: AssetId,
    product: ImportedProductId,
}

impl AssetProductRef {
    pub fn new(
        source: StableAssetId,
        product: ImportedProductId,
    ) -> Result<Self, AssetProductIdentityError> {
        let source = AssetId::try_from(source).map_err(|_| AssetProductIdentityError::NilSource)?;
        Ok(Self::from_asset_id(source, product))
    }

    /// Pairs a non-nil source ID with one of its imported products.
    #[must_use]
    pub const fn from_asset_id(source: AssetId, product: ImportedProductId) -> Self {
        Self { source, product }
    }

    #[must_use]
    pub const fn primary(source: AssetId) -> Self {
        Self::from_asset_id(source, ImportedProductId::PRIMARY)
    }

    /// Derives an auxiliary identity from the source UUID and the exact bytes of a stable name.
    #[must_use]
    pub fn named(source: AssetId, name: &str) -> Option<Self> {
        if name.is_empty() {
            return None;
        }
        let id = Uuid::new_v5(&source.as_uuid(), name.as_bytes());
        Some(Self::from_asset_id(source, ImportedProductId(Some(id))))
    }

    #[must_use]
    pub const fn source(self) -> StableAssetId {
        StableAssetId::from_uuid(self.source.as_uuid())
    }

    #[must_use]
    pub const fn source_id(self) -> AssetId {
        self.source
    }

    #[must_use]
    pub const fn product(self) -> ImportedProductId {
        self.product
    }

    #[must_use]
    pub const fn is_primary(self) -> bool {
        self.product.as_subproduct().is_none()
    }

    /// Encodes two UUIDs in network byte order. A nil product UUID selects the primary product.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 32] {
        let mut bytes = [0; 32];
        let (source, product) = bytes.split_at_mut(16);
        source.copy_from_slice(self.source.as_uuid().as_bytes());
        if let Some(subproduct) = self.product.as_subproduct() {
            product.copy_from_slice(subproduct.as_bytes());
        }
        bytes
    }

    /// Decodes a product reference and rejects a nil source UUID.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, AssetProductIdentityError> {
        let (source, product) = bytes.split_at(16);
        let source = Uuid::from_slice(source).expect("source has a fixed UUID length");
        let product = Uuid::from_slice(product).expect("product has a fixed UUID length");
        Self::new(
            StableAssetId::from_uuid(source),
            ImportedProductId((!product.is_nil()).then_some(product)),
        )
    }
}

impl fmt::Debug for AssetProductRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AssetProductRef")
            .field("source", &StableAssetId::from(self.source))
            .field("product", &self.product)
            .finish()
    }
}

impl fmt::Display for AssetProductRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.source, self.product)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetProductIdentityError {
    InvalidProductText,
    NilProduct,
    NilSource,
}

impl fmt::Display for AssetProductIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidProductText => "product identity requires canonical UUID text",
            Self::NilProduct => "an auxiliary product identity must be non-nil",
            Self::NilSource => "a product reference requires a non-nil source identity",
        })
    }
}

impl Error for AssetProductIdentityError {}

#[cfg(feature = "serde")]
mod wire {
    use super::*;
    use serde::{Deserialize, Serialize, de, ser::SerializeStruct};

    impl Serialize for ImportedProductId {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut record = serializer
                .serialize_struct("ImportedProductId", if self.0.is_some() { 2 } else { 1 })?;
            match self.0 {
                None => record.serialize_field("kind", "primary")?,
                Some(id) => {
                    record.serialize_field("kind", "subproduct")?;
                    record.serialize_field("id", &id.to_string())?;
                }
            }
            record.end()
        }
    }

    impl<'de> Deserialize<'de> for ImportedProductId {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            #[derive(Deserialize)]
            #[serde(field_identifier, rename_all = "snake_case")]
            enum Field {
                Kind,
                Id,
            }

            struct ProductVisitor;

            impl<'de> de::Visitor<'de> for ProductVisitor {
                type Value = ImportedProductId;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("an imported product identity record")
                }

                fn visit_map<M: de::MapAccess<'de>>(
                    self,
                    mut map: M,
                ) -> Result<Self::Value, M::Error> {
                    let mut kind = None;
                    let mut id = None;
                    while let Some(field) = map.next_key()? {
                        match field {
                            Field::Kind => {
                                if kind.is_some() {
                                    return Err(de::Error::duplicate_field("kind"));
                                }
                                kind = Some(map.next_value::<String>()?);
                            }
                            Field::Id => {
                                if id.is_some() {
                                    return Err(de::Error::duplicate_field("id"));
                                }
                                id = Some(map.next_value::<String>()?);
                            }
                        }
                    }
                    let kind = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                    match kind.as_str() {
                        "primary" if id.is_none() => Ok(ImportedProductId::PRIMARY),
                        "primary" => Err(de::Error::unknown_field("id", &["kind"])),
                        "subproduct" => {
                            let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                            ImportedProductId::parse_subproduct(&id).map_err(de::Error::custom)
                        }
                        _ => Err(de::Error::unknown_variant(
                            &kind,
                            &["primary", "subproduct"],
                        )),
                    }
                }
            }

            // A record uses MapAccess in JSON and RON, but never accepts positional sequences.
            deserializer.deserialize_struct("ImportedProductId", &["kind", "id"], ProductVisitor)
        }
    }

    fn canonical_source(value: &str) -> Result<StableAssetId, &'static str> {
        const EXPECTED: &str = "source identity requires canonical UUID text";
        if value.len() != 36 {
            return Err(EXPECTED);
        }
        let id = StableAssetId::parse_str(value).map_err(|_| EXPECTED)?;
        if id.to_string() != value {
            return Err(EXPECTED);
        }
        Ok(id)
    }

    impl Serialize for AssetProductRef {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut record = serializer.serialize_struct("AssetProductRef", 2)?;
            record.serialize_field("source", &self.source())?;
            record.serialize_field("product", &self.product)?;
            record.end()
        }
    }

    impl<'de> Deserialize<'de> for AssetProductRef {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            #[derive(Deserialize)]
            #[serde(field_identifier, rename_all = "snake_case")]
            enum Field {
                Source,
                Product,
            }

            struct ReferenceVisitor;

            impl<'de> de::Visitor<'de> for ReferenceVisitor {
                type Value = AssetProductRef;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a source-scoped asset product reference record")
                }

                fn visit_map<M: de::MapAccess<'de>>(
                    self,
                    mut map: M,
                ) -> Result<Self::Value, M::Error> {
                    let mut source = None;
                    let mut product = None;
                    while let Some(field) = map.next_key()? {
                        match field {
                            Field::Source => {
                                if source.is_some() {
                                    return Err(de::Error::duplicate_field("source"));
                                }
                                let value = map.next_value::<String>()?;
                                source = Some(canonical_source(&value).map_err(de::Error::custom)?);
                            }
                            Field::Product => {
                                if product.is_some() {
                                    return Err(de::Error::duplicate_field("product"));
                                }
                                product = Some(map.next_value::<ImportedProductId>()?);
                            }
                        }
                    }
                    let source = source.ok_or_else(|| de::Error::missing_field("source"))?;
                    let product = product.ok_or_else(|| de::Error::missing_field("product"))?;
                    AssetProductRef::new(source, product).map_err(de::Error::custom)
                }
            }

            deserializer.deserialize_struct(
                "AssetProductRef",
                &["source", "product"],
                ReferenceVisitor,
            )
        }
    }
}
