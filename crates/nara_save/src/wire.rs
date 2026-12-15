use nara_core::wire::{ByteReader, WireError};
use nara_reflect::{ComponentCodecError, Schema};

use super::{SaveError, SaveLocation};

const MAGIC: &[u8; 4] = b"NSAV";
const FORMAT_VERSION: u16 = 1;
const VERSION_PREFIX_BYTES: usize = 6;
const PREFIX_BYTES: usize = 32;
pub(super) const HEADER_BYTES: usize = 64;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum encoded size of a single NSAV copy, including its header.
pub const MAX_SAVE_BYTES: usize = HEADER_BYTES + MAX_PAYLOAD_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SaveSchema {
    pub(super) version: u16,
    hash: [u8; 16],
}

impl SaveSchema {
    pub(super) fn of<T: Schema>() -> Result<Self, SaveError> {
        let schema = T::cached_type_schema()?;
        if !schema.supports_postcard() {
            return Err(ComponentCodecError::PostcardUnavailable.into());
        }
        let schema_version = schema.version().get();
        let version = u16::try_from(schema_version)
            .ok()
            .filter(|&version| version != 0)
            .ok_or(SaveError::InvalidSchemaVersion(schema_version))?;
        let mut hash = [0; 16];
        hash.copy_from_slice(&schema.postcard_schema_hash().as_bytes()[..16]);
        Ok(Self { version, hash })
    }
}

pub(super) struct SaveFile<'a> {
    pub(super) schema: SaveSchema,
    bytes: &'a [u8],
}

impl<'a> SaveFile<'a> {
    pub(super) fn parse(
        bytes: &'a [u8],
        location: impl FnOnce() -> SaveLocation,
    ) -> Result<Self, SaveError> {
        let corrupt = |reason| SaveError::Corrupt {
            path: location(),
            reason,
        };
        let mut reader = ByteReader::new(bytes);
        if let Err(error) = reader.expect_header(MAGIC, FORMAT_VERSION) {
            return Err(match error {
                WireError::UnsupportedVersion(version) => {
                    SaveError::UnsupportedFormatVersion(version)
                }
                WireError::InvalidMagic if bytes.len() >= VERSION_PREFIX_BYTES => {
                    corrupt("invalid NSAV magic")
                }
                _ => corrupt("truncated NSAV prefix"),
            });
        }
        if !valid_size(bytes.len()) {
            return Err(corrupt("file size is outside the NSAV limits"));
        }
        let (Ok(version), Ok(flags), Ok(len), Ok(hash), Ok(checksum)) = (
            reader.u16(),
            reader.u32(),
            reader.u32(),
            reader.array::<16>(),
            reader.array::<32>(),
        ) else {
            return Err(corrupt("truncated NSAV header"));
        };
        let payload = reader.as_slice();
        if len as usize != payload.len() {
            return Err(corrupt("payload length does not match the header"));
        }
        if digest(&bytes[..PREFIX_BYTES], payload).as_bytes() != &checksum {
            return Err(corrupt("BLAKE3 digest mismatch"));
        }
        if flags != 0 {
            return Err(corrupt("nonzero NSAV v1 flags"));
        }
        if version == 0 {
            return Err(corrupt("zero schema version"));
        }
        Ok(Self {
            schema: SaveSchema { version, hash },
            bytes,
        })
    }

    pub(super) fn payload(&self) -> &[u8] {
        &self.bytes[HEADER_BYTES..]
    }

    pub(super) fn decode<T: Schema>(
        &self,
        expected: SaveSchema,
        location: impl FnOnce() -> SaveLocation,
    ) -> Result<T, SaveError> {
        if self.schema.version != expected.version {
            return Err(SaveError::SchemaVersionMismatch {
                expected: expected.version,
                found: self.schema.version,
            });
        }
        if self.schema.hash != expected.hash {
            return Err(SaveError::SchemaHashMismatch);
        }
        T::decode_postcard(self.payload()).map_err(|source| SaveError::Decode {
            path: location(),
            source,
        })
    }
}

pub(super) const fn valid_size(size: usize) -> bool {
    size >= HEADER_BYTES && size <= MAX_SAVE_BYTES
}

pub(super) fn encode(schema: SaveSchema, payload: &[u8]) -> Result<Vec<u8>, SaveError> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(SaveError::PayloadTooLarge(payload.len()));
    }
    let mut bytes = Vec::with_capacity(HEADER_BYTES + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(&schema.version.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&schema.hash);
    let checksum = digest(&bytes, payload);
    bytes.extend_from_slice(checksum.as_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

fn digest(prefix: &[u8], payload: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(prefix);
    hasher.update(payload);
    hasher.finalize()
}
