use std::{
    fmt::{self, Debug, Formatter},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_RUNTIME_ASSET_ID: AtomicU64 = AtomicU64::new(1);

/// An opaque process-local ID for a runtime asset slot. Persist an [`crate::AssetRef`] to refer to
/// the asset across runs.
///
/// ```compile_fail,E0599
/// let _ = nara_asset_core::AssetHandleId::from_raw(1);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetHandleId(u64);

impl AssetHandleId {
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    pub(crate) fn allocate() -> Result<Self, crate::AssetError> {
        // Keep provenance available even when the server is temporarily
        // borrowed out of the World. IDs are opaque and process-local.
        let sequence = Self::allocate_from(&NEXT_RUNTIME_ASSET_ID)?;
        sequence
            .0
            .checked_mul(4)
            .map(Self)
            .ok_or(crate::AssetError::IdSpaceExhausted)
    }

    pub(crate) fn allocate_anonymous() -> Result<Self, crate::AssetError> {
        Self::allocate().map(|id| Self(id.0 | 1))
    }

    pub(crate) fn allocate_managed() -> Result<Self, crate::AssetError> {
        Self::allocate().map(|id| Self(id.0 | 3))
    }

    #[must_use]
    pub const fn is_server_anonymous(self) -> bool {
        self.0 & 3 == 3
    }

    #[must_use]
    pub const fn is_anonymous(self) -> bool {
        self.0 & 1 != 0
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
