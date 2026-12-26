#[cfg(feature = "runtime")]
use std::collections::BTreeSet;

use super::NpakEntry;
#[cfg(feature = "runtime")]
use super::{NpakError, STAGED_DIRECTORY_SCRATCH_BYTES, SegmentId};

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
        Self::desktop_default()
    }
}

impl SegmentBudgetConfig {
    /// Generous native desktop segment budgets (preserving existing 256 MiB / 512 MiB defaults).
    #[must_use]
    pub const fn desktop_default() -> Self {
        Self {
            transfer_bytes: 1024 * 1024,
            input_decode_bytes: 512 * 1024 * 1024,
            resident_output_bytes: 256 * 1024 * 1024,
            gpu_staging_bytes: 32 * 1024 * 1024,
        }
    }

    /// Standard WebGPU browser segment budgets aligned with the 1 GiB combined / 512 MiB CPU tier.
    #[must_use]
    pub const fn wasm_standard() -> Self {
        Self {
            transfer_bytes: 1024 * 1024,
            input_decode_bytes: 96 * 1024 * 1024,
            resident_output_bytes: 128 * 1024 * 1024,
            gpu_staging_bytes: 16 * 1024 * 1024,
        }
    }

    /// Constrained mobile/Safari browser segment budgets aligned with the 512 MiB combined / 256 MiB CPU tier.
    #[must_use]
    pub const fn wasm_constrained() -> Self {
        Self {
            transfer_bytes: 512 * 1024,
            input_decode_bytes: 48 * 1024 * 1024,
            resident_output_bytes: 64 * 1024 * 1024,
            gpu_staging_bytes: 8 * 1024 * 1024,
        }
    }

    /// Selects [`Self::wasm_standard`] on Wasm targets and [`Self::desktop_default`] on native.
    #[must_use]
    pub const fn for_target() -> Self {
        #[cfg(target_family = "wasm")]
        {
            Self::wasm_standard()
        }
        #[cfg(not(target_family = "wasm"))]
        {
            Self::desktop_default()
        }
    }
}

#[cfg(feature = "runtime")]
#[repr(C)]
pub(super) struct ResidentProduct<B = super::segments::SharedProductBytes> {
    pub entry: NpakEntry,
    pub bytes: B,
}

#[cfg(not(feature = "runtime"))]
#[repr(C)]
pub(super) struct ResidentProduct<B = u32> {
    pub entry: NpakEntry,
    pub bytes: B,
}

// On wasm32: ResidentProduct holds NpakEntry + SharedProductBytes (1 Arc ptr = 1 u32), and each
// SharedProductBytes owns one heap ArcInner<SharedProductBacking> containing 2 Arc refcount words,
// Box<[u8]> (2 words), and SegmentBudgetLease (3 words: Arc<Budgets> + SegmentMemory + usize).
const WEB_SHARED_BACKING_OVERHEAD: u64 = (2 + 2 + 3) * 4;
const WEB_PRODUCT_OVERHEAD: u64 =
    size_of::<ResidentProduct<u32>>() as u64 + WEB_SHARED_BACKING_OVERHEAD;
#[cfg(all(target_arch = "wasm32", feature = "runtime"))]
const _: () = assert!(
    WEB_PRODUCT_OVERHEAD
        == (size_of::<ResidentProduct>()
            + 2 * size_of::<usize>()
            + size_of::<super::segments::SharedProductBacking>()) as u64
);

impl SegmentBudgetConfig {
    /// The residency charge for a Web product, including the resident directory record and shared
    /// budget-lease control block.
    pub const fn web_resident_product_bytes(decoded_bytes: u64) -> u64 {
        decoded_bytes.saturating_add(WEB_PRODUCT_OVERHEAD)
    }

    #[cfg(feature = "runtime")]
    pub const fn resident_product_bytes(decoded_bytes: u64) -> u64 {
        if cfg!(target_arch = "wasm32") {
            Self::web_resident_product_bytes(decoded_bytes)
        } else {
            let overhead = size_of::<ResidentProduct>()
                + 2 * size_of::<usize>()
                + size_of::<super::segments::SharedProductBacking>();
            decoded_bytes.saturating_add(overhead as u64)
        }
    }
}

#[cfg(feature = "runtime")]
impl SegmentBudgetConfig {
    /// Encoded bytes stay live alongside the parsed TOC throughout sequential decoding.
    pub fn staged_input_bytes(encoded: u64, products: u32) -> u64 {
        encoded
            .saturating_add(u64::from(products) * size_of::<NpakEntry>() as u64)
            .saturating_add(STAGED_DIRECTORY_SCRATCH_BYTES as u64)
    }

    /// Each product is decoded in turn, so only the largest workspace overlaps staging.
    pub fn decode_peak(
        entries: &[NpakEntry],
        mut workspace: impl FnMut(&NpakEntry) -> Result<usize, NpakError>,
    ) -> Result<usize, NpakError> {
        entries
            .iter()
            .try_fold(0usize, |peak, entry| Ok(peak.max(workspace(entry)?)))
    }

    /// Inspect actual stored lengths and frame windows after codec fallback. Only the TOC
    /// and up to 18 bytes of each Zstd frame are needed, even for large packs.
    #[cfg(not(target_family = "wasm"))]
    pub fn inspect_staged_pack(
        reader: &mut (impl std::io::Read + std::io::Seek),
        encoded: u64,
        products: u32,
        mut visit: impl FnMut(&NpakEntry, usize),
    ) -> Result<u64, NpakError> {
        reader.rewind()?;
        let (entries, _) = super::read_toc(reader, encoded, Some(products as usize))?;
        let scratch = Self::decode_peak(&entries, |entry| {
            let bytes = if entry.compression == super::NpakCompression::Zstd {
                let mut header = [0; 18];
                let len = header.len().min(entry.stored_len as usize);
                reader.seek(std::io::SeekFrom::Start(entry.offset))?;
                reader.read_exact(&mut header[..len])?;
                super::zstd_decode::staged_workspace(
                    &header[..len],
                    entry.uncompressed_len as usize,
                    entry.reference(),
                )?
            } else {
                0
            };
            visit(entry, bytes);
            Ok(bytes)
        })?;
        Ok(Self::staged_input_bytes(encoded, products).saturating_add(scratch as u64))
    }

    /// A browser mount retains BOOT even when the requested pack has no edge to it.
    /// Only residency accumulates across a closure. Its input buffers are released in turn.
    pub fn web_resident_peak<'a>(
        root: SegmentId,
        links: impl FnMut(SegmentId) -> Option<&'a [SegmentId]>,
        mut resident: impl FnMut(SegmentId) -> u64,
    ) -> Result<(u64, BTreeSet<SegmentId>), SegmentId> {
        let mut closure = Self::dependency_closure(root, links)?;
        closure.insert(SegmentId::BOOT);
        let bytes = closure
            .iter()
            .fold(0u64, |sum, &id| sum.saturating_add(resident(id)));
        Ok((bytes, closure))
    }

    /// The same sorted, deduplicated load set drives prefetch and peak residency checks.
    pub fn dependency_closure<'a>(
        root: SegmentId,
        mut links: impl FnMut(SegmentId) -> Option<&'a [SegmentId]>,
    ) -> Result<BTreeSet<SegmentId>, SegmentId> {
        let mut seen = BTreeSet::new();
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            if seen.insert(id) {
                pending.extend_from_slice(links(id).ok_or(id)?);
            }
        }
        Ok(seen)
    }
}
