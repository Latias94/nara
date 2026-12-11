use super::NpakEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentBudgetConfig {
    /// Total reserved transfer views across concurrent GETs.
    pub transfer_bytes: usize,
    /// Encoded packs, TOC parsing, and temporary decompression storage.
    pub input_decode_bytes: usize,
    /// Decoded cooked products and their resident directory. Caller-owned copies are separate.
    pub resident_output_bytes: usize,
    /// Upload memory reserved by a renderer via `reserve_gpu_staging`.
    pub gpu_staging_bytes: usize,
}

impl Default for SegmentBudgetConfig {
    fn default() -> Self {
        Self {
            transfer_bytes: 1024 * 1024,
            input_decode_bytes: 512 * 1024 * 1024,
            resident_output_bytes: 256 * 1024 * 1024,
            gpu_staging_bytes: 32 * 1024 * 1024,
        }
    }
}

#[repr(C)]
pub(crate) struct ResidentProduct<B = Vec<u8>> {
    pub(crate) entry: NpakEntry,
    pub(crate) bytes: B,
}

// The Wasm Vec has three 32-bit words. Both record variants use the same entry and alignment.
const WEB_PRODUCT_OVERHEAD: u64 = size_of::<ResidentProduct<[u32; 3]>>() as u64;
#[cfg(target_arch = "wasm32")]
const _: () = assert!(WEB_PRODUCT_OVERHEAD == size_of::<ResidentProduct>() as u64);

impl SegmentBudgetConfig {
    /// The residency charge for a Web product, including the resident directory record.
    pub const fn web_resident_product_bytes(decoded_bytes: u64) -> u64 {
        decoded_bytes.saturating_add(WEB_PRODUCT_OVERHEAD)
    }

    #[cfg(feature = "runtime")]
    pub(crate) const fn resident_product_bytes(decoded_bytes: usize) -> usize {
        decoded_bytes + size_of::<ResidentProduct>()
    }
}
