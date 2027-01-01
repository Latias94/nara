//! The game verifies NSAV with its save schema and owns local and remote CAS.
mod ledger;
mod reconcile;
use crate::{PlatformError, PlatformRequestId};
pub use ledger::*;
pub use reconcile::*;
#[derive(Clone)]
pub enum CloudRequest {
    Get {
        slot: String,
    },
    /// None requires an absent object. A provider must enforce this atomically.
    Put {
        slot: String,
        expected_etag: Option<String>,
        /// None publishes a versioned tombstone.
        bytes: Option<Vec<u8>>,
    },
}
pub trait CloudStorageService {
    fn submit(&mut self, id: PlatformRequestId, request: CloudRequest)
    -> Result<(), PlatformError>;
}

impl CloudRequest {
    pub(crate) fn slot(&self) -> &str {
        match self {
            Self::Get { slot } | Self::Put { slot, .. } => slot,
        }
    }
    pub(crate) fn validate(&self) -> Result<(), PlatformError> {
        if self.slot().is_empty()
            || matches!(self, Self::Put {expected_etag: Some(tag), ..} if tag.is_empty())
        {
            Err(PlatformError::InvalidCloudSlot)
        } else {
            Ok(())
        }
    }
}
