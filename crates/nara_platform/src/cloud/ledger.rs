use super::{CloudContent, CloudRequest, SyncDecision, reconcile};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageDurability {
    Strict,
    Relaxed,
    Unknown,
    Volatile,
}
impl StorageDurability {
    pub fn persistent(self) -> bool {
        matches!(self, Self::Strict | Self::Relaxed)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudSyncOwnership {
    NaraManaged,
    ProviderAutoCloud,
}
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CloudError {
    #[error("cloud path or slot already claimed or unsafe")]
    Ownership,
    #[error("operation already pending or incompatible with current content")]
    InvalidOperation,
    #[error("stale cloud receipt")]
    StaleReceipt,
}
#[derive(Default)]
pub struct CloudOwnershipRegistry {
    paths: BTreeSet<PathBuf>,
    slots: BTreeSet<String>,
}
impl CloudOwnershipRegistry {
    /// Supply the storage backend's canonical absolute path and fully qualified logical slot.
    pub fn claim(
        &mut self,
        path: &Path,
        slot: &str,
        owner: CloudSyncOwnership,
        excluded_from_auto_cloud: bool,
    ) -> Result<(), CloudError> {
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || slot.is_empty()
            || self.slots.contains(slot)
            || (owner == CloudSyncOwnership::NaraManaged && !excluded_from_auto_cloud)
        {
            return Err(CloudError::Ownership);
        }
        #[cfg(windows)]
        let path = PathBuf::from(path.to_string_lossy().to_lowercase());
        if !self.paths.insert(path.to_path_buf()) {
            return Err(CloudError::Ownership);
        }
        self.slots.insert(slot.into());
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct LocalRevision {
    pub incarnation: u64,
    pub revision: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub enum SyncDirection {
    #[schema(discriminant = 0)]
    Upload,
    #[schema(discriminant = 1)]
    Download,
}
#[derive(Clone, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
pub struct CloudSyncOperation {
    pub operation_id: String,
    pub direction: SyncDirection,
    pub baseline_local: LocalRevision,
    pub baseline_cloud: Option<String>,
    /// None represents an explicit tombstone, never an unreadable or missing copy.
    pub candidate_digest: Option<String>,
    pub provider_id: String,
    pub account_generation: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, nara_reflect::Schema)]
#[schema(
    crate = "nara_reflect",
    id = "nara.platform.CloudSyncLedger",
    version = 1
)]
pub struct CloudSyncLedger {
    pub slot_id: String,
    pub local_revision: Option<LocalRevision>,
    pub cloud_etag: Option<String>,
    pub last_synced_content_digest: Option<String>,
    pub tombstone: bool,
    pub operation: Option<CloudSyncOperation>,
}
impl CloudSyncLedger {
    pub fn base(&self) -> CloudContent {
        match (&self.last_synced_content_digest, self.tombstone) {
            (None, true) => CloudContent::Tombstone,
            (None, false) => CloudContent::Absent,
            (Some(hex), false) => blake3::Hash::from_hex(hex)
                .map_or(CloudContent::Corrupted, |hash| {
                    CloudContent::Verified(hash.into())
                }),
            _ => CloudContent::Corrupted,
        }
    }
    pub fn decide(
        &self,
        revision: LocalRevision,
        local: CloudContent,
        remote: CloudContent,
    ) -> SyncDecision {
        if self.operation.is_some() {
            return SyncDecision::Deferred;
        }
        if self
            .local_revision
            .is_some_and(|old| old.incarnation != revision.incarnation)
        {
            return SyncDecision::Conflict;
        }
        reconcile(self.base(), local, remote)
    }
    /// Persist the resulting intent before issuing either conditional write.
    pub fn begin(
        &mut self,
        op: CloudSyncOperation,
        local: CloudContent,
        remote: CloudContent,
    ) -> Result<(), CloudError> {
        let candidate = match (self.decide(op.baseline_local, local, remote), op.direction) {
            (SyncDecision::UploadLocal, SyncDirection::Upload) => local,
            (SyncDecision::DownloadCloud, SyncDirection::Download)
                if op.baseline_cloud.is_some() =>
            {
                remote
            }
            _ => return Err(CloudError::InvalidOperation),
        };
        let digest = match candidate {
            CloudContent::Verified(hash) => Some(blake3::Hash::from(hash).to_hex().to_string()),
            CloudContent::Tombstone => None,
            _ => return Err(CloudError::InvalidOperation),
        };
        if op.operation_id.is_empty()
            || op.provider_id.is_empty()
            || self.slot_id.is_empty()
            || op.candidate_digest != digest
            || op.baseline_cloud.is_some() != (remote != CloudContent::Absent)
            || op.baseline_cloud.as_ref().is_some_and(String::is_empty)
        {
            return Err(CloudError::InvalidOperation);
        }
        self.operation = Some(op);
        Ok(())
    }
    pub fn upload(&self, verified_bytes: Option<Vec<u8>>) -> Result<CloudRequest, CloudError> {
        let op = self
            .operation
            .as_ref()
            .ok_or(CloudError::InvalidOperation)?;
        if self.slot_id.is_empty()
            || op.direction != SyncDirection::Upload
            || verified_bytes
                .as_deref()
                .map(|bytes| blake3::hash(bytes).to_hex().to_string())
                != op.candidate_digest
        {
            return Err(CloudError::InvalidOperation);
        }
        Ok(CloudRequest::Put {
            slot: self.slot_id.clone(),
            expected_etag: op.baseline_cloud.clone(),
            bytes: verified_bytes,
        })
    }
    /// Release only a definitively rejected operation. An ambiguous result must
    /// retain the original intent for inspection after restart.
    pub fn rejected(&mut self, op: &CloudSyncOperation) -> Result<(), CloudError> {
        if self.operation.as_ref() != Some(op) {
            return Err(CloudError::StaleReceipt);
        }
        self.operation = None;
        Ok(())
    }

    /// Confirm the exact version sent. Newer local writes remain dirty.
    pub fn confirm(
        &mut self,
        op: &CloudSyncOperation,
        revision: LocalRevision,
        etag: String,
    ) -> Result<(), CloudError> {
        if self.operation.as_ref() != Some(op)
            || etag.is_empty()
            || match op.direction {
                SyncDirection::Upload => revision != op.baseline_local,
                SyncDirection::Download => {
                    op.baseline_cloud.as_ref() != Some(&etag)
                        || revision.incarnation != op.baseline_local.incarnation
                        || Some(revision.revision) != op.baseline_local.revision.checked_add(1)
                }
            }
        {
            return Err(CloudError::StaleReceipt);
        }
        self.local_revision = Some(revision);
        self.cloud_etag = Some(etag);
        self.last_synced_content_digest
            .clone_from(&op.candidate_digest);
        self.tombstone = op.candidate_digest.is_none();
        self.operation = None;
        Ok(())
    }
}
