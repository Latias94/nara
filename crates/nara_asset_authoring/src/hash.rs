//! Deterministic content hashing for native authoring paths.

pub use blake3::{Hash, Hasher};

/// Inputs larger than this threshold use BLAKE3's rayon-backed update when enabled.
pub const PARALLEL_HASH_THRESHOLD_BYTES: usize = 256 * 1024;

/// Hashes bytes with the native parallel path for large buffers when the feature is enabled.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> blake3::Hash {
    #[cfg(all(feature = "parallel-hash", not(target_family = "wasm")))]
    if bytes.len() > PARALLEL_HASH_THRESHOLD_BYTES {
        let mut hasher = blake3::Hasher::new();
        hasher.update_rayon(bytes);
        return hasher.finalize();
    }
    blake3::hash(bytes)
}

/// Preserve length prefixes and domain separators in streaming cache digests.
#[cfg(feature = "cook")]
pub(crate) fn update(hash: &mut blake3::Hasher, bytes: &[u8]) {
    #[cfg(all(feature = "parallel-hash", not(target_family = "wasm")))]
    if bytes.len() > PARALLEL_HASH_THRESHOLD_BYTES {
        hash.update_rayon(bytes);
        return;
    }
    hash.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_bytes_is_bit_exact_at_all_threshold_sizes() {
        for length in [
            0,
            1,
            PARALLEL_HASH_THRESHOLD_BYTES - 1,
            PARALLEL_HASH_THRESHOLD_BYTES,
            PARALLEL_HASH_THRESHOLD_BYTES + 1,
            512 * 1024,
        ] {
            let bytes: Vec<_> = (0..length)
                .map(|index| (index as u8).wrapping_mul(31))
                .collect();
            assert_eq!(hash_bytes(&bytes), blake3::hash(&bytes));
        }
    }
}
