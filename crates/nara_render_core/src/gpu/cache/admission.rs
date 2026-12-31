use super::{GpuImageCache, ImageAsset, WgpuRenderError, bc, mip_streaming::ResolvedMipPlan};
use nara_render_settings::{GpuByteBudget, GpuByteReservation};
use std::sync::Arc;

/// Sampled residency and the submission that paid for fallback backing have
/// different lifetimes. Only the latter follows a replaced texture to retirement.
#[derive(Clone)]
pub(super) struct ImageReservation {
    sampled: GpuByteReservation,
    pub(super) backing: Option<GpuByteReservation>,
}
impl ImageReservation {
    pub(super) fn bytes(&self) -> u64 {
        self.sampled.bytes()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ImageUploadCost {
    pub resident_bytes: u64,
    pub staging_bytes: usize,
    pub minimum_staging_bytes: usize,
    pub decoded_fallback: bool,
}

const fn staging_total(previous: usize, pitch: usize, rows: usize) -> Option<usize> {
    match pitch.checked_mul(rows) {
        Some(bytes) => previous.checked_add(bytes),
        None => None,
    }
}

// Exercise the actual target's usize arithmetic during wasm32 cargo check.
#[cfg(target_pointer_width = "32")]
const _: () = {
    let pitch = 16_384 * 4;
    let rows = 16_384 * 4;
    assert!(staging_total(0, pitch, rows - 1).is_some());
    assert!(staging_total(0, pitch, rows).is_none());
    assert!(staging_total(pitch, pitch, rows - 1).is_none());
};

impl ResolvedMipPlan {
    /// Only the prefix ending at upload_end needs staging. The entire destination
    /// needs backing, including the overlap copied on the GPU during a migration.
    pub(super) fn upload_cost(
        &self,
        asset: &ImageAsset,
        layers: u32,
        upload_end: u32,
    ) -> Result<ImageUploadCost, WgpuRenderError> {
        let decoded_fallback = !self.format.is_compressed() && !asset.format().is_uncompressed();
        let (bw, bh) = self.format.block_dimensions();
        let block = self
            .format
            .block_copy_size(None)
            .expect("sampled color format");
        let mut resident_bytes = 0u64;
        let mut staging_bytes = 0usize;
        let mut minimum_staging_bytes = 0;
        let overflow = || WgpuRenderError::Capacity("image upload size");
        for level in self.base_mip..asset.mip_level_count() {
            let extent = self
                .physical_extent
                .mip_extent(level - self.base_mip)
                .ok_or_else(overflow)?;
            let pitch = extent
                .width
                .div_ceil(bw)
                .checked_mul(block)
                .ok_or_else(overflow)?;
            let rows = u64::from(extent.height.div_ceil(bh)) * u64::from(layers);
            resident_bytes = u64::from(pitch)
                .checked_mul(rows)
                .and_then(|n| resident_bytes.checked_add(n))
                .ok_or_else(overflow)?;
            if level < upload_end {
                let pitch = if decoded_fallback {
                    bc::aligned_pitch(extent.width as usize, block as usize)?
                } else {
                    pitch as usize
                };
                minimum_staging_bytes = minimum_staging_bytes.max(pitch);
                let rows = usize::try_from(rows).map_err(|_| overflow())?;
                staging_bytes = staging_total(staging_bytes, pitch, rows).ok_or_else(overflow)?;
            }
        }
        Ok(ImageUploadCost {
            resident_bytes,
            staging_bytes,
            minimum_staging_bytes,
            decoded_fallback,
        })
    }
}

#[derive(Clone)]
pub(in crate::gpu) struct AttachmentBudget {
    pub limit: u64,
    pub used: u64,
    pub history: u64,
    pub decoded: Arc<GpuByteBudget>,
}

impl AttachmentBudget {
    pub fn new(limit: u64, used: u64) -> Self {
        Self {
            limit,
            used,
            history: 0,
            decoded: Arc::new(GpuByteBudget::new(limit)),
        }
    }
    pub fn remaining(&self) -> u64 {
        self.limit
            .saturating_sub(self.used)
            .saturating_sub(self.history)
            .saturating_sub(self.decoded.used())
    }

    pub fn check(&self, resource: &'static str, requested: u64) -> Result<(), WgpuRenderError> {
        if requested > self.remaining() {
            return Err(WgpuRenderError::ByteBudget {
                resource,
                requested,
                used: self
                    .used
                    .saturating_add(self.history)
                    .saturating_add(self.decoded.used()),
                limit: self.limit,
            });
        }
        Ok(())
    }

    pub fn charge(&mut self, bytes: u64) -> Result<(), WgpuRenderError> {
        self.check("UI offscreen attachments", bytes)?;
        self.used += bytes;
        Ok(())
    }
}

impl GpuImageCache {
    pub(super) fn check_staging(&self, cost: ImageUploadCost) -> Result<(), WgpuRenderError> {
        if cost.minimum_staging_bytes > self.staging_bytes_per_frame {
            return Err(WgpuRenderError::ByteBudget {
                resource: "image staging row",
                requested: cost.minimum_staging_bytes as u64,
                used: 0,
                limit: self.staging_bytes_per_frame as u64,
            });
        }
        Ok(())
    }

    pub(super) fn reserve_image(
        &mut self,
        cost: ImageUploadCost,
        shrinking_copy: bool,
    ) -> Result<ImageReservation, WgpuRenderError> {
        let requested = cost.resident_bytes;
        let used = self.sampled.used();
        let limit = self.sampled.limit();
        let exceeded = || WgpuRenderError::ByteBudget {
            resource: "sampled images",
            requested,
            used,
            limit,
        };
        // A live cap cut can leave native sources already over budget. Only
        // pure shrinking copies may draw on migration headroom to recover.
        // Both allocations remain charged until commit or rollback.
        let headroom = self
            .streaming
            .config
            .migration_headroom_bytes
            .saturating_sub(self.streaming.pending_migration_bytes);
        if shrinking_copy
            && !cost.decoded_fallback
            && cost.staging_bytes == 0
            && used > limit
            && requested <= limit.min(headroom)
        {
            self.sampled.set_limit(used.saturating_add(requested));
            let reservation = self.sampled.reserve(requested);
            self.sampled.set_limit(limit);
            return Ok(ImageReservation {
                sampled: reservation.ok_or_else(exceeded)?,
                backing: None,
            });
        }
        self.reserve_backing(requested, cost.decoded_fallback)
    }

    pub(super) fn reserve_backing(
        &self,
        requested: u64,
        fallback: bool,
    ) -> Result<ImageReservation, WgpuRenderError> {
        let sampled = self
            .sampled
            .reserve(requested)
            .ok_or(WgpuRenderError::ByteBudget {
                resource: "sampled images",
                requested,
                used: self.sampled.used(),
                limit: self.sampled.limit(),
            })?;
        let backing = if fallback && let Some(budget) = &self.attachments {
            budget.check("decoded image backing", requested)?;
            Some(
                budget
                    .decoded
                    .reserve(requested)
                    .ok_or(WgpuRenderError::Capacity("fallback backing"))?,
            )
        } else {
            None
        };
        Ok(ImageReservation { sampled, backing })
    }
}
