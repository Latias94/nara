use crate::*;

/// The digest covers the canonical NGLY payload, excluding its container.
pub(crate) fn catalog_digest(bytes: &[u8]) -> CatalogDigest {
    CatalogDigest(*blake3::hash(bytes).as_bytes())
}

pub fn encode_cooked(_catalog: &GameplayCatalogSpec) -> Result<Vec<u8>, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn decode_cooked(_bytes: &[u8]) -> Result<GameplayCatalogAsset, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn validate_cooked(_bytes: &[u8]) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}

pub const MAGIC: [u8; 4] = *b"NGLY";

pub const VERSION: u16 = 1;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_header_is_not_a_catalog() {
        let header = [78, 71, 76, 89, 1, 0, 0, 0, 0, 0, 0, 0];
        assert!(validate_cooked(&header).is_err());
        assert!(decode_cooked(&header).is_err());
    }
}
