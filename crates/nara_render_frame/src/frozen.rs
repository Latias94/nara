use std::sync::Arc;

/// Why a captured feature can no longer be recorded on the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetInvalidationReason {
    SizeChanged {
        extracted: [u32; 2],
        current: [u32; 2],
    },
    DeviceEpochMismatch {
        extracted: u64,
        current: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum FrozenTargetOutcome {
    Valid,
    Cancelled(TargetInvalidationReason),
}

/// Owned feature input. Clones share the extracted data, even when T is not Clone.
#[derive(Debug)]
pub struct FrozenFeatureFrame<T> {
    snapshot: Arc<T>,
    frame_index: u64,
    source_generation: u64,
    presentation_stamp: u64,
    target_size: [u32; 2],
    gpu_epoch: u64,
}

impl<T> Clone for FrozenFeatureFrame<T> {
    fn clone(&self) -> Self {
        Self {
            snapshot: Arc::clone(&self.snapshot),
            ..*self
        }
    }
}

impl<T> FrozenFeatureFrame<T> {
    pub fn new(
        snapshot: T,
        frame_index: u64,
        source_generation: u64,
        presentation_stamp: u64,
        target_size: [u32; 2],
        gpu_epoch: u64,
    ) -> Self {
        Self {
            snapshot: Arc::new(snapshot),
            frame_index,
            source_generation,
            presentation_stamp,
            target_size,
            gpu_epoch,
        }
    }

    pub fn snapshot(&self) -> &T {
        &self.snapshot
    }

    pub const fn frame_index(&self) -> u64 {
        self.frame_index
    }

    /// Producer counter, scoped to its runtime or independent source kind.
    pub const fn source_generation(&self) -> u64 {
        self.source_generation
    }

    /// Submission number, or zero before submission.
    pub const fn presentation_stamp(&self) -> u64 {
        self.presentation_stamp
    }

    pub const fn target_size(&self) -> [u32; 2] {
        self.target_size
    }

    pub const fn gpu_epoch(&self) -> u64 {
        self.gpu_epoch
    }

    #[must_use]
    pub fn is_valid_for(&self, target_size: [u32; 2], gpu_epoch: u64) -> bool {
        self.target_outcome(target_size, gpu_epoch) == FrozenTargetOutcome::Valid
    }

    pub fn target_outcome(&self, target_size: [u32; 2], gpu_epoch: u64) -> FrozenTargetOutcome {
        if self.gpu_epoch != gpu_epoch {
            FrozenTargetOutcome::Cancelled(TargetInvalidationReason::DeviceEpochMismatch {
                extracted: self.gpu_epoch,
                current: gpu_epoch,
            })
        } else if self.target_size != target_size {
            FrozenTargetOutcome::Cancelled(TargetInvalidationReason::SizeChanged {
                extracted: self.target_size,
                current: target_size,
            })
        } else {
            FrozenTargetOutcome::Valid
        }
    }
}
