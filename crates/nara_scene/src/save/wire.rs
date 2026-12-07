use nara_reflect::{ComponentCodecError, Schema};

use super::{SaveError, SaveLocation};

const MAGIC: &[u8; 4] = b"NSAV";
const FORMAT_VERSION: u16 = 2;
pub(super) const VERSION_PREFIX_BYTES: usize = 6;
const PREFIX_BYTES: usize = 32;
pub(super) const HEADER_BYTES: usize = 64;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum encoded size of a single NSAV copy, including its header.
pub const MAX_SAVE_BYTES: usize = HEADER_BYTES + MAX_PAYLOAD_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SaveSchema {
    pub(super) version: u16,
    hash: [u8; 16],
}

impl SaveSchema {
    pub(super) fn of<T: Schema>() -> Result<Self, SaveError> {
        let schema = T::type_schema()?;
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
        if let Err(error) = check_version(bytes) {
            return Err(error.at(location));
        }
        let corrupt = |reason| SaveError::Corrupt {
            path: location(),
            reason,
        };
        if !valid_size(bytes.len()) {
            return Err(corrupt("file size is outside the NSAV limits"));
        }

        let (header, payload) = bytes.split_at(HEADER_BYTES);
        let len = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
        if len as usize != payload.len() {
            return Err(corrupt("payload length does not match the header"));
        }
        if digest(&header[..PREFIX_BYTES], payload).as_bytes() != &header[PREFIX_BYTES..] {
            return Err(corrupt("BLAKE3 digest mismatch"));
        }
        if header[8..12] != [0; 4] {
            return Err(corrupt("nonzero NSAV v2 flags"));
        }
        let version = u16::from_le_bytes([header[6], header[7]]);
        if version == 0 {
            return Err(corrupt("zero schema version"));
        }
        let mut hash = [0; 16];
        hash.copy_from_slice(&header[16..PREFIX_BYTES]);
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

pub(super) enum VersionError {
    Corrupt(&'static str),
    Unsupported(u16),
}

impl VersionError {
    pub(super) fn at(self, location: impl FnOnce() -> SaveLocation) -> SaveError {
        match self {
            Self::Corrupt(reason) => SaveError::Corrupt {
                path: location(),
                reason,
            },
            Self::Unsupported(version) => SaveError::UnsupportedFormatVersion(version),
        }
    }
}

pub(super) fn check_version(bytes: &[u8]) -> Result<(), VersionError> {
    let Some(prefix) = bytes.first_chunk::<VERSION_PREFIX_BYTES>() else {
        return Err(VersionError::Corrupt("truncated NSAV prefix"));
    };
    if &prefix[..4] != MAGIC {
        return Err(VersionError::Corrupt("invalid NSAV magic"));
    }
    let version = u16::from_le_bytes([prefix[4], prefix[5]]);
    if version != FORMAT_VERSION {
        return Err(VersionError::Unsupported(version));
    }
    Ok(())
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
