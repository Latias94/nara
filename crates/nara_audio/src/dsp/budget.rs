use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use crate::AudioError;

/// Estimated mixer DSP memory limit, including voice sends and chains in flight.
pub const MAX_MIXER_DSP_MEMORY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DspFormat(u64);

impl DspFormat {
    pub(crate) fn at_rate(rate: u32) -> Self {
        Self(rate as u64)
    }
    pub(crate) fn sample_rate(self) -> u32 {
        (self.0 as u32).max(1)
    }
}

#[derive(Clone)]
pub(crate) struct DspBudget(Arc<BudgetState>);

struct BudgetState {
    format: AtomicU64,
    rendered_frames: AtomicU64,
    bytes: AtomicUsize,
}

impl DspBudget {
    pub(crate) fn new(fixed_bytes: usize) -> Self {
        Self(Arc::new(BudgetState {
            format: AtomicU64::new(0),
            rendered_frames: AtomicU64::new(0),
            bytes: AtomicUsize::new(fixed_bytes),
        }))
    }

    pub(crate) fn record_frames(&self, frames: usize) {
        self.0
            .rendered_frames
            .fetch_add(frames as u64, Ordering::Relaxed);
    }

    pub(crate) fn rendered_frames(&self) -> u64 {
        self.0.rendered_frames.load(Ordering::Relaxed)
    }

    pub(crate) fn format(&self) -> DspFormat {
        DspFormat(self.0.format.load(Ordering::Acquire))
    }

    pub(super) fn publish_sample_rate(&self, sample_rate: u32) {
        let previous = self.0.format.load(Ordering::Relaxed);
        if previous as u32 != sample_rate {
            // Distinguish a return to an earlier rate from the original format.
            let revision = ((previous >> 32) as u32).wrapping_add(1);
            let format = (u64::from(revision) << 32) | u64::from(sample_rate);
            self.0.format.store(format, Ordering::Release);
        }
    }

    pub(crate) fn check(&self, additional_bytes: usize) -> Result<(), AudioError> {
        let requested_bytes = self
            .0
            .bytes
            .load(Ordering::Relaxed)
            .saturating_add(additional_bytes);
        if requested_bytes > MAX_MIXER_DSP_MEMORY_BYTES {
            return Err(AudioError::DspMemoryBudgetExceeded {
                requested_bytes,
                limit_bytes: MAX_MIXER_DSP_MEMORY_BYTES,
            });
        }
        Ok(())
    }

    /// Called on the control thread after checking the total cost of the operation.
    pub(crate) fn reserve(&self, bytes: usize) -> DspReservation {
        self.0.bytes.fetch_add(bytes, Ordering::Relaxed);
        DspReservation {
            budget: self.clone(),
            bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        self.0.bytes.load(Ordering::Relaxed)
    }
}

pub(crate) struct DspReservation {
    budget: DspBudget,
    bytes: usize,
}

impl Drop for DspReservation {
    fn drop(&mut self) {
        self.budget.0.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
