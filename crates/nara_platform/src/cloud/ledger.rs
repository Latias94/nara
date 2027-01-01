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
        #[cfg(any(windows, target_os = "macos"))]
        let path = ownership_path(path);
        #[cfg(not(any(windows, target_os = "macos")))]
        let path = path.to_path_buf();
        if !self.paths.insert(path) {
            return Err(CloudError::Ownership);
        }
        self.slots.insert(slot.into());
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn ownership_path(path: &Path) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = Vec::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        bytes.extend_from_slice(chunk.valid().to_lowercase().as_bytes());
        bytes.extend_from_slice(chunk.invalid());
    }
    std::ffi::OsString::from_vec(bytes).into()
}

#[cfg(windows)]
fn ownership_path(path: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let units = windows_path_key(path.as_os_str().encode_wide());
    std::ffi::OsString::from_wide(&units).into()
}

// Preserve unpaired UTF-16 surrogates and normalize both verbatim disk and UNC paths.
#[cfg(any(windows, test))]
fn windows_path_key(path: impl IntoIterator<Item = u16>) -> Vec<u16> {
    let mut units = Vec::new();
    for decoded in char::decode_utf16(path) {
        match decoded {
            Ok(c) => {
                for lower in c.to_lowercase() {
                    units.extend_from_slice(lower.encode_utf16(&mut [0; 2]));
                }
            }
            Err(error) => units.push(error.unpaired_surrogate()),
        }
    }
    if units.starts_with(&br"\\?\".map(u16::from)) {
        units.drain(..4);
        if units.starts_with(&br"unc\".map(u16::from)) {
            units.splice(..4, r"\\".encode_utf16());
        }
    }
    units
}

#[test]
fn windows_verbatim_prefixes_preserve_unc_roots_and_unpaired_surrogates() {
    let key = |path: &str| windows_path_key(path.encode_utf16());
    assert_eq!(key(r"\\?\SÄVE"), key("säve"));
    assert_eq!(key(r"\\?\UNC\SÄVE"), key(r"\\säve"));
    assert_ne!(windows_path_key([0xd800]), windows_path_key([0xd801]));
    assert_ne!(windows_path_key([0xd800]), key("\u{fffd}"));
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
fn valid_digest(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl CloudSyncLedger {
    fn regressed(&self, revision: LocalRevision) -> bool {
        self.local_revision.is_some_and(|old| {
            old.incarnation != revision.incarnation || revision.revision < old.revision
        })
    }
    fn validate_operation(&self, op: &CloudSyncOperation) -> Result<(), CloudError> {
        let has_base = self.base() != CloudContent::Absent;
        let needs_etag = op.direction == SyncDirection::Download || has_base;
        if op.operation_id.is_empty()
            || !crate::valid_identifier(&op.provider_id)
            || self.regressed(op.baseline_local)
            || op.baseline_cloud.as_deref() == Some("")
            || (op.direction == SyncDirection::Download && op.baseline_local.revision == u64::MAX)
            || op.baseline_cloud.is_some() != needs_etag
            || op
                .candidate_digest
                .as_deref()
                .is_some_and(|hex| !valid_digest(hex))
            || (has_base && op.candidate_digest == self.last_synced_content_digest)
        {
            return Err(CloudError::InvalidOperation);
        }
        Ok(())
    }
    /// Validate persisted v1 state before acting on a restored intent.
    pub fn validate(&self) -> Result<(), CloudError> {
        let synced = self.last_synced_content_digest.is_some() || self.tombstone;
        if self.local_revision.is_some() != synced
            || self.cloud_etag.is_some() != synced
            || self.slot_id.is_empty()
            || self.cloud_etag.as_deref() == Some("")
            || self.base() == CloudContent::Corrupted
        {
            return Err(CloudError::InvalidOperation);
        }
        if let Some(op) = &self.operation {
            self.validate_operation(op)?;
        }
        Ok(())
    }
    pub fn base(&self) -> CloudContent {
        match (&self.last_synced_content_digest, self.tombstone) {
            (None, true) => CloudContent::Tombstone,
            (None, false) => CloudContent::Absent,
            (Some(hex), false) if valid_digest(hex) => blake3::Hash::from_hex(hex)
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
        if self.validate().is_err() {
            return SyncDecision::Conflict;
        }
        if self.operation.is_some() {
            return SyncDecision::Deferred;
        }
        if self.regressed(revision) {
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
        self.validate()?;
        self.validate_operation(&op)?;
        let candidate = match (self.decide(op.baseline_local, local, remote), op.direction) {
            (SyncDecision::UploadLocal, SyncDirection::Upload) => local,
            (SyncDecision::DownloadCloud, SyncDirection::Download) => remote,
            _ => return Err(CloudError::InvalidOperation),
        };
        let digest = match candidate {
            CloudContent::Verified(hash) => Some(blake3::Hash::from(hash).to_hex().to_string()),
            CloudContent::Tombstone => None,
            _ => return Err(CloudError::InvalidOperation),
        };
        if op.candidate_digest != digest
            || op.baseline_cloud.is_some() != (remote != CloudContent::Absent)
        {
            return Err(CloudError::InvalidOperation);
        }
        self.operation = Some(op);
        Ok(())
    }
    pub fn upload(&self, verified_bytes: Option<Vec<u8>>) -> Result<CloudRequest, CloudError> {
        self.validate()?;
        let op = self
            .operation
            .as_ref()
            .ok_or(CloudError::InvalidOperation)?;
        if op.direction != SyncDirection::Upload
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
        self.validate()?;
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
