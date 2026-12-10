use std::{
    fmt::{self, Debug, Display, Formatter},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{AssetProductRef, ImportedProductId};
use nara_core::source::{AssetPathError, AssetSourcePath, StableAssetId, StableAssetIdError};

static NEXT_RUNTIME_ASSET_ID: AtomicU64 = AtomicU64::new(1);

/// An opaque process-local ID for a runtime asset slot. Persist an [`AssetRef`] to refer to
/// the asset across runs.
///
/// ```compile_fail,E0599
/// let _ = nara_asset::AssetHandleId::from_raw(1);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetHandleId(u64);

impl AssetHandleId {
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    pub(crate) fn allocate() -> Result<Self, crate::AssetError> {
        Self::allocate_from(&NEXT_RUNTIME_ASSET_ID)
    }

    fn allocate_from(allocator: &AtomicU64) -> Result<Self, crate::AssetError> {
        loop {
            let current = allocator.load(Ordering::Relaxed);
            let next = current
                .checked_add(1)
                .ok_or(crate::AssetError::IdSpaceExhausted)?;
            if allocator
                .compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(Self(current));
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/identity_allocation.rs"]
mod allocation_tests;

impl Debug for AssetHandleId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("AssetHandleId")
            .field(&self.0)
            .finish()
    }
}

/// An authored relative alias interpreted through an explicit [`AssetPathScope`].
///
/// This lexical value grants no filesystem access; resolution requires an explicit scope.
///
/// The alias and canonical source types are intentionally distinct, even when they contain the
/// same path spelling:
///
/// ```compile_fail,E0308
/// let source = nara_asset::AssetSourcePath::new("assets/player.png").unwrap();
/// let _: &nara_asset::AssetPath = &source;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetPath(AssetSourcePath);

impl AssetPath {
    pub fn new(path: impl Into<String>) -> Result<Self, AssetPathError> {
        Ok(Self(AssetSourcePath::new(path)?))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Display for AssetPath {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// An owned binding from authored aliases to canonical source locations.
///
/// Scopes compare exact case and complete path segments. They neither grant file access nor
/// install a default reference root in a catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AssetPathScope {
    prefix: Option<AssetSourcePath>,
}

impl AssetPathScope {
    pub const ROOT: Self = Self { prefix: None };

    #[must_use]
    pub const fn under(prefix: AssetSourcePath) -> Self {
        Self {
            prefix: Some(prefix),
        }
    }

    #[must_use]
    pub const fn prefix(&self) -> Option<&AssetSourcePath> {
        self.prefix.as_ref()
    }

    #[must_use]
    pub fn resolve(&self, path: &AssetPath) -> AssetSourcePath {
        match &self.prefix {
            Some(prefix) => prefix.joined(&path.0),
            None => path.0.clone(),
        }
    }

    /// Borrows the local spelling without allocating an authored alias.
    #[must_use]
    pub fn relative_path<'a>(&self, path: &'a AssetSourcePath) -> Option<&'a str> {
        let local = match &self.prefix {
            Some(prefix) => path
                .as_str()
                .strip_prefix(prefix.as_str())?
                .strip_prefix('/')?,
            None => path.as_str(),
        };
        if local.is_empty() {
            return None;
        }
        Some(local)
    }

    #[must_use]
    pub fn relativize(&self, path: &AssetSourcePath) -> Option<AssetPath> {
        self.relative_path(path).map(|local| {
            AssetPath::new(local.to_owned())
                .expect("a complete-segment suffix of a validated source path is valid")
        })
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for AssetPath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for AssetPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let path = <String as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(path).map_err(serde::de::Error::custom)
    }
}

/// A complete authored asset selection.
///
/// Paths and stable source IDs select the primary product. A product reference preserves both
/// its source identity and its explicit primary or auxiliary product selection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AssetRef {
    Path(AssetPath),
    StableId(StableAssetId),
    Product(AssetProductRef),
}

impl AssetRef {
    pub fn path(path: impl Into<String>) -> Result<Self, AssetPathError> {
        Ok(Self::Path(AssetPath::new(path)?))
    }

    pub fn stable_id(id: impl AsRef<str>) -> Result<Self, StableAssetIdError> {
        Ok(Self::StableId(StableAssetId::parse_str(id)?))
    }

    #[must_use]
    pub const fn product(reference: AssetProductRef) -> Self {
        Self::Product(reference)
    }

    /// Returns only a path selection; explicit product references are never projected to a path.
    #[must_use]
    pub fn as_path(&self) -> Option<&AssetPath> {
        match self {
            Self::Path(path) => Some(path),
            Self::StableId(_) | Self::Product(_) => None,
        }
    }

    /// Returns only a stable-ID selection, preserving explicit product selections as `None`.
    #[must_use]
    pub fn as_stable_id(&self) -> Option<StableAssetId> {
        match self {
            Self::StableId(id) => Some(*id),
            Self::Path(_) | Self::Product(_) => None,
        }
    }

    #[must_use]
    pub const fn as_product(&self) -> Option<AssetProductRef> {
        match self {
            Self::Product(reference) => Some(*reference),
            Self::Path(_) | Self::StableId(_) => None,
        }
    }

    /// Reports whether this reference selects the source's primary product.
    #[must_use]
    pub fn is_primary(&self) -> bool {
        match self {
            Self::Path(_) | Self::StableId(_) => true,
            Self::Product(reference) => reference.product() == ImportedProductId::PRIMARY,
        }
    }
}

impl From<AssetProductRef> for AssetRef {
    fn from(reference: AssetProductRef) -> Self {
        Self::product(reference)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for AssetRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("AssetRef", 2)?;
        match self {
            Self::Path(path) => {
                state.serialize_field("kind", "path")?;
                state.serialize_field("value", path.as_str())?;
            }
            Self::StableId(id) => {
                state.serialize_field("kind", "stable_id")?;
                state.serialize_field("value", &id.to_string())?;
            }
            Self::Product(reference) => {
                state.serialize_field("kind", "product")?;
                state.serialize_field("value", reference)?;
            }
        }
        state.end()
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for AssetRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, value::MapAccessDeserializer};

        #[derive(serde::Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Kind,
            Value,
        }

        // The two payload shapes can be decoded before kind without buffering an untyped tree.
        enum Payload {
            Text(String),
            Product(AssetProductRef),
        }

        impl<'de> serde::Deserialize<'de> for Payload {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct PayloadVisitor;

                impl<'de> de::Visitor<'de> for PayloadVisitor {
                    type Value = Payload;

                    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                        formatter.write_str("asset reference text or a complete product record")
                    }

                    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        Ok(Payload::Text(value.to_owned()))
                    }

                    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                        Ok(Payload::Text(value))
                    }

                    fn visit_map<M: de::MapAccess<'de>>(
                        self,
                        map: M,
                    ) -> Result<Self::Value, M::Error> {
                        <AssetProductRef as serde::Deserialize>::deserialize(
                            MapAccessDeserializer::new(map),
                        )
                        .map(Payload::Product)
                    }
                }

                deserializer.deserialize_any(PayloadVisitor)
            }
        }

        struct ReferenceVisitor;

        impl<'de> de::Visitor<'de> for ReferenceVisitor {
            type Value = AssetRef;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("an asset reference record")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut kind = None;
                let mut value = None;
                while let Some(field) = map.next_key()? {
                    match field {
                        Field::Kind => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value::<String>()?);
                        }
                        Field::Value => {
                            if value.is_some() {
                                return Err(de::Error::duplicate_field("value"));
                            }
                            value = Some(map.next_value::<Payload>()?);
                        }
                    }
                }
                let kind = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                let value = value.ok_or_else(|| de::Error::missing_field("value"))?;
                match (kind.as_str(), value) {
                    ("path", Payload::Text(value)) => {
                        AssetRef::path(value).map_err(de::Error::custom)
                    }
                    ("stable_id", Payload::Text(value)) => {
                        AssetRef::stable_id(value).map_err(de::Error::custom)
                    }
                    ("product", Payload::Product(reference)) => Ok(AssetRef::Product(reference)),
                    ("path" | "stable_id" | "product", _) => Err(de::Error::custom(
                        "asset reference kind does not match its value",
                    )),
                    _ => Err(de::Error::unknown_variant(
                        &kind,
                        &["path", "stable_id", "product"],
                    )),
                }
            }
        }

        deserializer.deserialize_struct("AssetRef", &["kind", "value"], ReferenceVisitor)
    }
}

impl Display for AssetRef {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(path) => formatter.write_str(path.as_str()),
            Self::StableId(id) => write!(formatter, "stable_id:{id}"),
            Self::Product(reference) => write!(formatter, "product:{reference}"),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/identity_reference.rs"]
mod reference_tests;
