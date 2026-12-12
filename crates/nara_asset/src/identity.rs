use std::{
    fmt::{self, Debug, Formatter},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_RUNTIME_ASSET_ID: AtomicU64 = AtomicU64::new(1);

/// An opaque process-local ID for a runtime asset slot. Persist an [`crate::AssetRef`] to refer to
/// the asset across runs.
///
/// ```compile_fail,E0599
/// let _ = nara_asset::AssetHandleId::from_raw(1);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetHandleId(u64);

impl AssetHandleId {
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    pub(crate) fn allocate() -> Result<Self, crate::AssetError> {
        Self::allocate_from(&NEXT_RUNTIME_ASSET_ID)
    }

    fn allocate_from(allocator: &AtomicU64) -> Result<Self, crate::AssetError> {
        loop {
            let current = allocator.load(Ordering::Relaxed);
            let next = current
                .checked_add(1)
                .ok_or(crate::AssetError::IdSpaceExhausted)?;
            if allocator
                .compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(Self(current));
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/identity_allocation.rs"]
mod allocation_tests;

impl Debug for AssetHandleId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("AssetHandleId")
            .field(&self.0)
            .finish()
    }
}
