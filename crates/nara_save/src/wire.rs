use nara_core::wire::{ByteReader, WireError};
use nara_reflect::{ComponentCodecError, Schema};

use super::{SaveError, SaveLocation};

const MAGIC: &[u8; 4] = b"NSAV";
const FORMAT_VERSION: u16 = 1;
const VERSION_PREFIX_BYTES: usize = 6;
const PREFIX_BYTES: usize = 32;
pub(super) const HEADER_BYTES: usize = 64;
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_MAX_COLLECTION_ELEMENTS: usize = 2_097_152;
pub const HARD_MAX_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;
pub const HARD_MAX_COLLECTION_ELEMENTS: usize = 1 << 24;

/// Maximum encoded size of one NSAV copy under the default policy.
pub const MAX_SAVE_BYTES: usize = HEADER_BYTES + DEFAULT_MAX_PAYLOAD_BYTES;

/// Limits apply independently to each NSAV copy. All entry points cap public
/// field values at the hard ceilings, including values built via struct literals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveLimits {
    pub max_payload_bytes: usize,
    pub max_collection_elements: usize,
}

impl SaveLimits {
    pub(crate) const DEFAULT: Self = Self {
        max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
        max_collection_elements: DEFAULT_MAX_COLLECTION_ELEMENTS,
    };

    /// Validates both requested limits. Zero permits only empty payloads or collections.
    pub fn new(
        max_payload_bytes: usize,
        max_collection_elements: usize,
    ) -> Result<Self, SaveError> {
        let limits = Self {
            max_payload_bytes,
            max_collection_elements,
        };
        if limits != limits.bounded() {
            return Err(SaveError::InvalidLimits);
        }
        Ok(limits)
    }

    pub(crate) fn bounded(self) -> Self {
        Self {
            max_payload_bytes: self.max_payload_bytes.min(HARD_MAX_PAYLOAD_BYTES),
            max_collection_elements: self
                .max_collection_elements
                .min(HARD_MAX_COLLECTION_ELEMENTS),
        }
    }

    #[must_use]
    pub fn max_save_bytes(self) -> usize {
        HEADER_BYTES + self.bounded().max_payload_bytes
    }

    pub(crate) fn postcard(self) -> nara_reflect::PostcardLimits {
        nara_reflect::PostcardLimits::new(self.bounded().max_collection_elements)
    }
}

impl Default for SaveLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    pub(super) fn parse_with_limits(
        bytes: &'a [u8],
        limits: SaveLimits,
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
        if bytes.len() > limits.max_save_bytes() {
            return Err(SaveError::PayloadTooLarge(bytes.len() - HEADER_BYTES));
        }
        let (Ok(version), Ok(flags)) = (reader.u16(), reader.u32()) else {
            return Err(corrupt("truncated NSAV header"));
        };
        // Future capabilities can change the interpretation of length and digest.
        if flags != 0 {
            return Err(SaveError::UnsupportedFlags { flags });
        }
        let (Ok(len), Ok(hash), Ok(checksum)) =
            (reader.u32(), reader.array::<16>(), reader.array::<32>())
        else {
            return Err(corrupt("truncated NSAV header"));
        };
        let payload = reader.as_slice();
        if len as usize != payload.len() {
            return Err(corrupt("payload length does not match the header"));
        }
        if digest(&bytes[..PREFIX_BYTES], payload).as_bytes() != &checksum {
            return Err(corrupt("BLAKE3 digest mismatch"));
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

    pub(super) fn decode_with_limits<T: Schema>(
        &self,
        expected: SaveSchema,
        limits: SaveLimits,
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
        Self::decode_payload(self.payload(), limits, location)
    }

    pub(super) fn decode_payload<T: Schema>(
        payload: &[u8],
        limits: SaveLimits,
        location: impl FnOnce() -> SaveLocation,
    ) -> Result<T, SaveError> {
        T::decode_postcard_with_limits(payload, limits.postcard()).map_err(|source| {
            let path = location();
            match source {
                ComponentCodecError::ElementBudgetExceeded { .. } => {
                    SaveError::ElementBudgetExceeded { path, source }
                }
                _ => SaveError::Decode { path, source },
            }
        })
    }
}

// The NSAV digest binds the schema and payload. Only compare it after parsing.
pub(super) fn stored_digest(bytes: &[u8]) -> [u8; 32] {
    bytes[PREFIX_BYTES..HEADER_BYTES]
        .try_into()
        .expect("NSAV header")
}

pub(super) fn encode(
    schema: SaveSchema,
    payload: &[u8],
    limits: SaveLimits,
) -> Result<Vec<u8>, SaveError> {
    if payload.len() > limits.bounded().max_payload_bytes {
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
