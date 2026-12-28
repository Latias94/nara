//! NGLY v1 uses little-endian integers, u32 lengths, strict presence bytes and
//! explicit u8 variant tags. Fields follow the frozen spec order.
use crate::*;
use nara_core::wire::{BoundedByteWriter, ByteReader};

mod codec;
pub(crate) mod validation;
use codec::{Decoder, Wire};

/// The digest covers the canonical NGLY payload, excluding its container.
pub(crate) fn catalog_digest(bytes: &[u8]) -> CatalogDigest {
    CatalogDigest(*blake3::hash(bytes).as_bytes())
}

/// Only the authoring layer may repair ordering.
pub fn encode_cooked(catalog: &GameplayCatalogSpec) -> Result<Vec<u8>, GameplayError> {
    validation::validate(catalog)?;
    encode_validated(catalog)
}

pub(crate) fn encode_validated(catalog: &GameplayCatalogSpec) -> Result<Vec<u8>, GameplayError> {
    let mut out = BoundedByteWriter::new(GameplayLimits::MAX.max_cooked_bytes);
    out.put_bytes(&MAGIC)?;
    out.put_u16(VERSION)?;
    out.put_u16(0)?;
    out.put_u32(0)?;
    catalog.write(&mut out)?;
    Ok(out.into_bytes())
}

pub fn decode_cooked(bytes: &[u8]) -> Result<GameplayCatalogAsset, GameplayError> {
    let mut input = Decoder {
        reader: ByteReader::bounded(bytes, GameplayLimits::MAX.max_cooked_bytes)?,
        size: bytes.len(),
        remaining: GameplayLimits::MAX.max_records,
    };
    input.reader.expect_header(&MAGIC, VERSION)?;
    if input.reader.u16()? != 0 || input.reader.u32()? != 0 {
        return Err(input.invalid("nonzero flags or reserved field"));
    }
    let spec = GameplayCatalogSpec::read(&mut input)?;
    input.reader.finish()?;
    validation::validate(&spec)?;
    Ok(GameplayCatalogAsset {
        spec,
        digest: catalog_digest(bytes),
    })
}

pub fn validate_cooked(bytes: &[u8]) -> Result<(), GameplayError> {
    decode_cooked(bytes).map(|_| ())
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
