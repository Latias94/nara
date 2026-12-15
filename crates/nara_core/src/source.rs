//! Authored source namespaces, independent of runtime or filesystem custody.

use std::{error::Error, fmt, str::FromStr};

use uuid::Uuid;

use crate::identity::uuid_identity;

mod asset_reference;
mod identity;
mod product_identity;
mod reference_demand;

pub use asset_reference::{AssetPath, AssetPathScope, AssetRef};
pub use identity::{
    AssetId, AssetPathError, AssetSourcePath, SourceDocumentBindingError, SourceDocumentKey,
    SourceDocumentKeyError, SourceDocumentKind, SourceDocumentOrigin,
};
pub use product_identity::{AssetProductIdentityError, AssetProductRef, ImportedProductId};
pub use reference_demand::AssetReferenceDemand;

uuid_identity!(
    SourceUniverseId,
    "Authored namespace for named and project-location sources.\n\n\
     The ID is distinct from a runtime, an opened document incarnation, or a stable asset.\n\
     Parsing never generates identity. Creation owners supply and persist their own fresh UUID.",
    SourceUniverseIdError,
    |_| SourceUniverseIdError::Invalid
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceUniverseIdError {
    Invalid,
    Nil,
}

impl fmt::Display for SourceUniverseIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => formatter.write_str("source universe must be a UUID"),
            Self::Nil => formatter.write_str("source universe must not be nil"),
        }
    }
}

impl Error for SourceUniverseIdError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_universe_is_non_nil_and_uses_uuid_equality() {
        assert_eq!(
            SourceUniverseId::try_from_uuid(Uuid::nil()),
            Err(SourceUniverseIdError::Nil)
        );
        let value: SourceUniverseId = "72011426-37e2-48ba-bc06-78841468889a".parse().unwrap();
        let upper: SourceUniverseId = "72011426-37E2-48BA-BC06-78841468889A".parse().unwrap();
        assert_eq!(value, upper);
        assert_eq!(value.to_string(), "72011426-37e2-48ba-bc06-78841468889a");
        assert!("not-a-universe".parse::<SourceUniverseId>().is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn source_universe_serde_preserves_the_validated_value() {
        let value: SourceUniverseId = "72011426-37e2-48ba-bc06-78841468889a".parse().unwrap();
        let bytes = serde_json::to_vec(&value).unwrap();
        assert_eq!(
            serde_json::from_slice::<SourceUniverseId>(&bytes).unwrap(),
            value
        );
        assert!(
            serde_json::from_str::<SourceUniverseId>("\"00000000-0000-0000-0000-000000000000\"")
                .is_err()
        );
    }
}
