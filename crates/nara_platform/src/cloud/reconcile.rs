#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudContent {
    Absent,
    Tombstone,
    Verified([u8; 32]),
    Unreadable,
    Corrupted,
}
impl CloudContent {
    /// Call only after typed NSAV verification. The digest covers the entire envelope.
    pub fn verified(bytes: &[u8]) -> Self {
        Self::Verified(blake3::hash(bytes).into())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDecision {
    InSync,
    UploadLocal,
    DownloadCloud,
    Conflict,
    Quarantined,
    Deferred,
}
pub fn reconcile(base: CloudContent, local: CloudContent, cloud: CloudContent) -> SyncDecision {
    use CloudContent::*;
    use SyncDecision::*;
    let all = [base, local, cloud];
    if all.contains(&Corrupted) {
        Quarantined
    } else if all.contains(&Unreadable) {
        Deferred
    } else if base != Absent && (local == Absent || cloud == Absent) {
        Conflict
    } else if local == cloud {
        InSync
    } else if cloud == base {
        UploadLocal
    } else if local == base {
        DownloadCloud
    } else {
        Conflict
    }
}
#[derive(Debug, thiserror::Error)]
#[error("retain both versions for explicit resolution")]
pub struct CloudMergeError;
pub trait CloudConflictResolver<T> {
    fn merge(&self, base: &T, local: &T, cloud: &T) -> Result<T, CloudMergeError>;
}
pub struct CloudConflict<T> {
    pub base: Option<T>,
    pub local: T,
    pub cloud: T,
}
impl<T> CloudConflict<T> {
    pub fn resolve(&self, resolver: &dyn CloudConflictResolver<T>) -> Result<T, CloudMergeError> {
        resolver.merge(
            self.base.as_ref().ok_or(CloudMergeError)?,
            &self.local,
            &self.cloud,
        )
    }
}
