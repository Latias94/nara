use std::sync::atomic::{AtomicU64, Ordering};

use super::{MemorySaveBackend, SaveBackend, SaveError, SaveLocation, SaveOperationId};

#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
mod browser;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
pub use browser::{
    ResilientWebSaveBackend, WebSaveInstallError, WebSaveStatus, install_web_save_backend,
};

/// Storage selected by a `ResilientWebSaveBackend` startup probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSaveBackendKind {
    IndexedDb,
    MemoryFallback,
}

/// A selection owns exactly one store. Later I/O errors leave the selection intact.
#[derive(Debug)]
enum LockedBackend<B> {
    IndexedDb(B),
    MemoryFallback {
        backend: MemorySaveBackend,
        reason: SaveError,
    },
}

impl<B: SaveBackend> LockedBackend<B> {
    fn from_probe(probe: Result<B, SaveError>) -> Self {
        match probe {
            Ok(backend) => Self::IndexedDb(backend),
            Err(reason) => Self::MemoryFallback {
                backend: MemorySaveBackend::default(),
                reason,
            },
        }
    }

    fn kind(&self) -> WebSaveBackendKind {
        match self {
            Self::IndexedDb(_) => WebSaveBackendKind::IndexedDb,
            Self::MemoryFallback { .. } => WebSaveBackendKind::MemoryFallback,
        }
    }

    fn fallback_reason(&self) -> Option<&SaveError> {
        match self {
            Self::IndexedDb(_) => None,
            Self::MemoryFallback { reason, .. } => Some(reason),
        }
    }

    fn backend(&self) -> &dyn SaveBackend {
        match self {
            Self::IndexedDb(backend) => backend,
            Self::MemoryFallback { backend, .. } => backend,
        }
    }

    fn new_operation_id(
        &self,
        persistent: impl FnOnce(&B) -> Result<SaveOperationId, SaveError>,
    ) -> Result<SaveOperationId, SaveError> {
        match self {
            Self::IndexedDb(backend) => persistent(backend),
            Self::MemoryFallback { .. } => {
                // Each fallback store is local to this browser session. Share the allocator
                // across roles and clones without depending on persistent storage or crypto.
                static NEXT: AtomicU64 = AtomicU64::new(1);
                NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .map(|id| SaveOperationId(u128::from(id)))
                .map_err(|_| SaveError::Backend {
                    location: SaveLocation::Slot("operation ID".into()),
                    message: "session operation ID counter exhausted".into(),
                })
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
