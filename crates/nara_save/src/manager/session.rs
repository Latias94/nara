use crate::store::{CommitIo, Recovery};
use std::sync::Arc;

use nara_reflect::Schema;

use super::{
    ManagedImportRequest, ManagedImportStatus, MigrationPolicy, SaveLifecycleEvent,
    SaveManagerConfig, SaveMerge, SaveRequestState, SaveSlotStatus,
};
use crate::{
    SaveBackend, SaveCommitReceipt, SaveCommitRequest, SaveError, SaveMutation, SaveOperationId,
    SaveRecoverySource, SaveRevision, SaveSlotKey, SaveStore, wire::SaveSchema,
};

pub(super) struct SaveView<T> {
    pub(super) last_quota: Option<(Option<u64>, Option<u64>)>,
    pub(super) quota: Option<(Option<u64>, Option<u64>)>,
    pub(super) events: std::collections::VecDeque<SaveLifecycleEvent>,
    pub(super) capabilities: Option<crate::SaveCapabilities>,
    pub(super) status: SaveSlotStatus,
    pub(super) request_state: SaveRequestState,
    pub(super) snapshot: Option<Arc<T>>,
    pub(super) revision: Option<SaveRevision>,
    pub(super) import: Option<(SaveOperationId, ManagedImportStatus)>,
    pub(super) receipt: Option<SaveCommitReceipt>,
    // A reload can publish external changes while a newer Web checkpoint waits for the worker.
    pub(super) reload_generation: u64,
}

impl<T> Default for SaveView<T> {
    fn default() -> Self {
        Self {
            status: SaveSlotStatus::Loading,
            last_quota: None,
            quota: None,
            events: Default::default(),
            capabilities: None,
            request_state: SaveRequestState::Opening,
            snapshot: None,
            revision: None,
            import: None,
            receipt: None,
            reload_generation: 0,
        }
    }
}

pub(super) fn quota_details(error: &SaveError) -> Option<(Option<u64>, Option<u64>)> {
    match error {
        SaveError::QuotaExceeded {
            required_bytes,
            available_bytes,
        } => Some((*required_bytes, *available_bytes)),
        _ => None,
    }
}

pub(super) fn is_terminal_write_error(error: &SaveError) -> bool {
    matches!(
        error,
        SaveError::PermissionDenied
            | SaveError::UnsupportedDatabaseVersion
            | SaveError::QuotaExceeded { .. }
            | SaveError::InvalidSlot(_)
            | SaveError::InvalidAppId(_)
            | SaveError::WrongNamespace { .. }
            | SaveError::PayloadTooLarge(_)
            | SaveError::ContainerTooLarge(_)
            | SaveError::ElementBudgetExceeded { .. }
            | SaveError::MigrationChain(_)
            | SaveError::InvalidSchemaVersion(_)
            | SaveError::Codec(_)
            | SaveError::UnsupportedFormatVersion(_)
            | SaveError::UnsupportedFlags { .. }
            | SaveError::UnsupportedContainerVersion(_)
            | SaveError::RevisionExhausted
    )
}

enum Baseline {
    Reload,
    Quarantined {
        revision: SaveRevision,
        message: String,
    },
    Observed(Option<SaveRevision>),
}

struct Checkpoint<T> {
    value: Arc<T>,
    merge: bool,
}

enum Pending<T> {
    Put(Checkpoint<T>),
    Delete {
        expected: Option<Option<SaveRevision>>,
    },
}

struct Attempt<T> {
    request: SaveCommitRequest,
    pending: Option<Pending<T>>,
    snapshot: Option<Arc<T>>,
    fingerprint: Option<blake3::Hash>,
}

// A checkpoint can automatically replay its CAS. Imports require explicit
// authorization for each replay, and get one observation during retirement.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportAction {
    CheckReceipt,
    Observed,
    ReplayOnce,
}

enum Submission<T> {
    Validate(ManagedImportRequest),
    Import(Attempt<T>, ImportAction),
    Checkpoint(Attempt<T>),
}

impl<T> Submission<T> {
    fn attempt(&self) -> Option<&Attempt<T>> {
        match self {
            Self::Validate(_) => None,
            Self::Checkpoint(attempt) | Self::Import(attempt, _) => Some(attempt),
        }
    }
}

pub(super) struct Session<T, B> {
    pub(super) store: SaveStore<B>,
    pub(super) view: SaveView<T>,
    pub(super) key: SaveSlotKey,
    schema: Option<SaveSchema>,
    merge: Option<Arc<dyn SaveMerge<T>>>,
    pub(super) migration: Option<MigrationPolicy>,
    baseline: Baseline,
    opening_rejected: bool,
    pub(super) unsupported_database_version: bool,
    copy_digests: (Option<blake3::Hash>, Option<blake3::Hash>),
    verified_primary: bool,
    queued: Option<Pending<T>>,
    submission: Option<Submission<T>>,
    pub(super) refresh_import: bool,
    pending_remote_merge: bool,
    pub(super) read_only_reason: Option<SaveError>,
    pub(super) direct_blocking: bool,
}

impl<T: Schema, B: SaveBackend> Session<T, B> {
    pub(super) fn new(config: &SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        Self {
            store: store.with_limits(config.limits),
            view: SaveView::default(),
            key: config.slot.clone(),
            schema: None,
            merge: config.merge.clone(),
            migration: config.migration.clone(),
            baseline: Baseline::Reload,
            opening_rejected: false,
            unsupported_database_version: false,
            copy_digests: (None, None),
            verified_primary: false,
            queued: None,
            submission: None,
            refresh_import: false,
            pending_remote_merge: false,
            read_only_reason: None,
            direct_blocking: false,
        }
    }

    #[cfg(any(unix, windows))]
    pub(super) fn new_blocking(config: &SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        Self {
            direct_blocking: true,
            ..Self::new(config, store)
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn set_read_only_reason(&mut self, reason: Option<SaveError>) {
        self.read_only_reason = reason;
        // A previously read-only revision can now require migration.
        self.baseline = Baseline::Reload;
    }

    fn unavailable(&self) -> SaveError {
        match &self.read_only_reason {
            Some(SaveError::QuotaExceeded {
                required_bytes,
                available_bytes,
            }) => SaveError::QuotaExceeded {
                required_bytes: *required_bytes,
                available_bytes: *available_bytes,
            },
            _ => SaveError::PermissionDenied,
        }
    }

    pub(super) fn queue(&mut self, value: T, merge: bool) {
        let needs_merge =
            |pending: &Pending<T>| matches!(pending, Pending::Put(checkpoint) if checkpoint.merge);
        let merge = merge
            || self.pending_remote_merge
            || self.queued.as_ref().is_some_and(needs_merge)
            || self
                .submission
                .as_ref()
                .and_then(Submission::attempt)
                .and_then(|attempt| attempt.pending.as_ref())
                .is_some_and(needs_merge);
        self.pending_remote_merge = false;
        self.queued = Some(Pending::Put(Checkpoint {
            value: Arc::new(value),
            merge,
        }));
    }

    pub(super) fn queue_delete(&mut self, stale: bool) {
        let expected = if stale {
            None
        } else {
            match self.baseline {
                Baseline::Observed(revision) => Some(revision),
                Baseline::Quarantined { revision, .. } => Some(Some(revision)),
                Baseline::Reload => None,
            }
        };
        self.queued = Some(Pending::Delete { expected });
    }

    pub(super) fn needs_retry(&self) -> bool {
        !self.unsupported_database_version
            && !self.suspended_checkpoint()
            && (self.has_pending_write()
                || (self.view.quota.is_none() && !matches!(self.baseline, Baseline::Observed(_))))
    }

    pub(super) fn has_pending_write(&self) -> bool {
        self.submission.is_some() || self.queued.is_some()
    }

    pub(super) fn begin_import(&mut self, request: ManagedImportRequest) -> Result<(), SaveError> {
        if self.unsupported_database_version {
            return Err(SaveError::UnsupportedDatabaseVersion);
        }
        let super::ManagedImportPolicy::RequireUnchanged = request.policy;
        if !self.store.backend().capabilities().writable {
            return Err(self.unavailable());
        }
        let current_revision = match self.baseline {
            Baseline::Observed(revision) => revision,
            Baseline::Quarantined { revision, .. } => {
                return Err(SaveError::Quarantined { revision });
            }
            Baseline::Reload => return Err(SaveError::SlotBusy),
        };
        if request.expected_revision != current_revision {
            return Err(SaveError::Conflict { current_revision });
        }
        self.view.import = Some((request.operation_id, ManagedImportStatus::Import));
        self.submission = Some(Submission::Validate(request));
        Ok(())
    }

    pub(super) fn retry_import(&mut self, id: SaveOperationId) -> Result<(), SaveError> {
        if self.unsupported_database_version {
            return Err(SaveError::UnsupportedDatabaseVersion);
        }
        match &mut self.submission {
            Some(Submission::Import(attempt, action)) if attempt.request.operation_id == id => {
                *action = ImportAction::ReplayOnce;
                Ok(())
            }
            _ => Err(SaveError::SlotBusy),
        }
    }

    pub(super) fn suspended_checkpoint(&self) -> bool {
        self.read_only_reason.is_some()
            && matches!(self.submission, Some(Submission::Checkpoint(_)))
    }
    pub(super) fn recovery_stalled(&self) -> bool {
        self.suspended_checkpoint()
            || (self.unsupported_database_version && self.has_pending_write())
            || matches!(
                self.submission,
                Some(Submission::Import(_, ImportAction::Observed))
            )
    }
    pub(super) fn needs_receipt_check(&self) -> bool {
        matches!(
            self.submission,
            Some(Submission::Import(_, ImportAction::CheckReceipt))
        )
    }
    #[cfg(any(unix, windows))]
    pub(super) fn is_write_request(&self) -> bool {
        self.has_pending_write()
            && !matches!(
                self.submission,
                Some(Submission::Import(
                    _,
                    ImportAction::CheckReceipt | ImportAction::Observed
                ))
            )
    }

    fn io(&self) -> CommitIo<'_, B> {
        CommitIo::new(self.store.backend(), self.direct_blocking)
    }

    pub(super) fn pending_operation(&self) -> Option<SaveOperationId> {
        self.submission
            .as_ref()?
            .attempt()
            .map(|a| a.request.operation_id)
    }

    async fn advance_submission(&mut self) -> Result<(), SaveError> {
        let (attempt, decision, action) = match self.submission.take().expect("submitted operation")
        {
            Submission::Validate(input) => {
                let digest = blake3::hash(&input.bytes);
                let (request, value) = SaveCommitRequest::verified_import::<T>(
                    self.key.clone(),
                    input.expected_revision,
                    input.operation_id,
                    input.bytes,
                    self.store.limits(),
                )?;
                let decision = Recovery::fresh(self.io().commit(&request).await);
                let attempt = Attempt {
                    request,
                    pending: None,
                    snapshot: Some(Arc::new(value)),
                    fingerprint: Some(digest),
                };
                (attempt, decision, Some(ImportAction::CheckReceipt))
            }
            Submission::Import(attempt, action) => {
                let replay = action == ImportAction::ReplayOnce;
                let decision = self.io().resume(&attempt.request, replay).await;
                let next = if replay {
                    ImportAction::CheckReceipt
                } else {
                    ImportAction::Observed
                };
                (attempt, decision, Some(next))
            }
            Submission::Checkpoint(attempt) => {
                let decision = self.io().resume(&attempt.request, true).await;
                (attempt, decision, None)
            }
        };
        if let Some((operation_id, cause, reason)) = decision.uncertainty() {
            if let Recovery::Indeterminate { last_error, .. } = &decision {
                #[cfg(not(any(unix, windows)))]
                if matches!(
                    last_error,
                    SaveError::QuotaExceeded { .. } | SaveError::PermissionDenied
                ) {
                    self.read_only_reason = Some(last_error.clone());
                }
                self.view.quota = quota_details(last_error);
                self.view.status = SaveSlotStatus::from_error(last_error);
            } else {
                self.view.status = SaveSlotStatus::Error(reason.clone());
            }
            self.view.request_state = SaveRequestState::Indeterminate {
                operation_id,
                cause,
                reason,
            };
            self.submission = Some(match action {
                Some(next) => Submission::Import(attempt, next),
                None => Submission::Checkpoint(attempt),
            });
            return decision.into_result().map(|_| ());
        }
        match decision.into_result() {
            Ok(receipt) => {
                let migration = attempt
                    .request
                    .migration_evidence
                    .as_ref()
                    .map(|e| e.source);
                self.confirm(receipt, attempt.snapshot, attempt.fingerprint, migration);
                if action.is_some() {
                    self.refresh_import = true;
                    self.view.import = Some((
                        receipt.operation_id,
                        ManagedImportStatus::Committed(receipt),
                    ));
                }
                Ok(())
            }
            Err(error) => {
                if let Some(pending @ Pending::Put(_)) = attempt.pending {
                    self.queued.get_or_insert(pending);
                }
                Err(error)
            }
        }
    }

    fn schema(&mut self) -> Result<SaveSchema, SaveError> {
        if let Some(schema) = self.schema {
            return Ok(schema);
        }
        let schema = SaveSchema::of::<T>()?;
        self.schema = Some(schema);
        Ok(schema)
    }

    pub(super) async fn advance(
        &mut self,
        operation_id: impl FnMut(&B) -> Result<SaveOperationId, SaveError>,
        refresh: bool,
    ) -> Result<(), SaveError> {
        self.view.quota = None;
        let had_write = self.has_pending_write();
        if had_write {
            self.opening_rejected = false;
        }
        let previous_receipt = self.view.receipt;
        let result = if matches!(
            self.submission,
            Some(Submission::Validate(_) | Submission::Import(..))
        ) {
            let id = self.view.import.as_ref().expect("admitted import").0;
            let result = self.advance_submission().await;
            if let Err(error) = &result {
                let status = match error {
                    SaveError::Conflict { current_revision } => {
                        self.refresh_import = true;
                        ManagedImportStatus::Conflict(*current_revision)
                    }
                    _ if self.pending_operation().is_some() => ManagedImportStatus::Indeterminate,
                    _ => ManagedImportStatus::Rejected(error.to_string()),
                };
                self.view.import = Some((id, status));
            }
            result
        } else {
            let refresh = refresh || self.refresh_import;
            let result = self.write_checkpoints(operation_id, refresh).await;
            self.refresh_import = false;
            result
        };
        if let Baseline::Observed(revision) = self.baseline {
            self.view.revision = revision;
        }
        #[cfg(not(any(unix, windows)))]
        if let Err(error @ (SaveError::PermissionDenied | SaveError::QuotaExceeded { .. })) =
            &result
        {
            self.read_only_reason = Some(error.clone());
        }
        self.view.capabilities = Some(self.store.backend().capabilities());
        // Public results may collapse a replay error to Indeterminate. Keep its actual status.
        if self.pending_operation().is_some() {
            self.unsupported_database_version =
                matches!(result, Err(SaveError::UnsupportedDatabaseVersion));
            return result;
        }
        self.view.quota = result
            .as_ref()
            .err()
            .or(self.read_only_reason.as_ref())
            .and_then(quota_details);
        // Keep the original decode error visible while the quarantined revision is unchanged.
        self.view.status = match (&result, &self.baseline) {
            (
                Ok(()) | Err(SaveError::Quarantined { .. }),
                Baseline::Quarantined { message, .. },
            ) => SaveSlotStatus::Error(message.clone()),
            (Ok(()), _)
                if self.read_only_reason.is_none()
                    && self.store.backend().capabilities().writable =>
            {
                SaveSlotStatus::Ready
            }
            (Ok(()), _) => SaveSlotStatus::ReadOnly(
                self.read_only_reason
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "Save storage is read-only.".into()),
            ),
            (Err(SaveError::PermissionDenied), _) if let Some(reason) = &self.read_only_reason => {
                SaveSlotStatus::ReadOnly(reason.to_string())
            }
            (Err(error), _) => SaveSlotStatus::from_error(error),
        };
        match &result {
            Ok(()) => {
                // A refresh can clear an opening failure, but a write rejection
                // remains observable until the next request.
                let recovered_open = self.view.status == SaveSlotStatus::Ready
                    && std::mem::take(&mut self.opening_rejected);
                if self.view.receipt == previous_receipt
                    && (had_write
                        || recovered_open
                        || matches!(
                            self.view.request_state,
                            SaveRequestState::Opening
                                | SaveRequestState::Accepted
                                | SaveRequestState::Writing
                                | SaveRequestState::Retrying { .. }
                        ))
                {
                    self.view.request_state = SaveRequestState::Idle;
                }
            }
            Err(error) => {
                self.unsupported_database_version =
                    matches!(error, SaveError::UnsupportedDatabaseVersion);
                let terminal =
                    !self.store.backend().capabilities().writable || is_terminal_write_error(error);
                // Only a refresh after confirmation may keep that confirmation visible.
                if self.view.receipt != previous_receipt
                    && self.queued.is_none()
                    && matches!(self.view.request_state, SaveRequestState::Committed(_))
                {
                    return result;
                }
                if terminal {
                    if let Some(Pending::Put(checkpoint)) = self.queued.take()
                        && checkpoint.merge
                    {
                        self.pending_remote_merge = true;
                    } else {
                        self.queued = None;
                    }
                }
                if had_write {
                    if !self.has_pending_write() {
                        self.view.request_state = SaveRequestState::Rejected(error.to_string());
                    } else {
                        self.view.request_state = SaveRequestState::Retrying {
                            reason: error.to_string(),
                        };
                    }
                } else if matches!(self.view.request_state, SaveRequestState::Opening)
                    || (self.unsupported_database_version
                        && matches!(self.view.request_state, SaveRequestState::Retrying { .. }))
                {
                    self.opening_rejected = terminal;
                    self.view.request_state = if terminal {
                        SaveRequestState::Rejected(error.to_string())
                    } else {
                        SaveRequestState::Retrying {
                            reason: error.to_string(),
                        }
                    };
                }
            }
        }
        result
    }

    async fn write_checkpoints(
        &mut self,
        mut operation_id: impl FnMut(&B) -> Result<SaveOperationId, SaveError>,
        mut refresh: bool,
    ) -> Result<(), SaveError> {
        // Bound work per update when several processes are contending on this slot.
        let mut retry_conflict = true;
        let mut next_reload = None;
        loop {
            if let Some(Submission::Checkpoint(attempt)) = &self.submission {
                let delete = matches!(attempt.pending, Some(Pending::Delete { .. }));
                match self.advance_submission().await {
                    // The recovered receipt can predate the current revision.
                    Ok(()) => refresh = true,
                    Err(error @ SaveError::Conflict { .. }) => {
                        self.baseline = Baseline::Reload;
                        if delete {
                            let _ = self.reload(&mut operation_id).await;
                            return Err(error);
                        }
                        if !std::mem::take(&mut retry_conflict) {
                            return Err(error);
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            if next_reload.is_some()
                || std::mem::take(&mut refresh)
                || !matches!(self.baseline, Baseline::Observed(_))
            {
                let reloaded = match next_reload.take() {
                    Some(reloaded) => reloaded,
                    None => self.reload(&mut operation_id).await?,
                };
                match reloaded {
                    Reload::Migration(mut request) => {
                        match self.io().fresh(&mut request, &mut operation_id, true).await {
                            Recovery::Committed(receipt) => {
                                self.record_receipt(
                                    receipt,
                                    request
                                        .migration_evidence
                                        .as_ref()
                                        .map(|evidence| evidence.source),
                                );
                                self.baseline = Baseline::Reload;
                            }
                            Recovery::AwaitingReceipt { .. } | Recovery::Indeterminate { .. } => {
                                self.submission = Some(Submission::Checkpoint(Attempt {
                                    request,
                                    pending: None,
                                    snapshot: self.view.snapshot.clone(),
                                    fingerprint: None,
                                }));
                            }
                            Recovery::DefinitivelyRejected(error) => return Err(error),
                        }
                        continue;
                    }
                    Reload::Unchanged | Reload::Observed => {}
                }
            }
            let Some(pending) = self.queued.as_ref() else {
                return Ok(());
            };
            // A successor owns the request state even if its CAS fails before submission.
            self.view.request_state = SaveRequestState::Writing;
            let revision = match self.baseline {
                Baseline::Observed(revision) => revision,
                Baseline::Quarantined { revision, .. }
                    if matches!(pending, Pending::Delete { .. }) =>
                {
                    Some(revision)
                }
                Baseline::Quarantined { revision, .. } => {
                    return Err(SaveError::Quarantined { revision });
                }
                Baseline::Reload => return Err(SaveError::Aborted),
            };
            if let Pending::Delete { expected } = pending
                && *expected != Some(revision)
            {
                self.queued = None;
                return Err(SaveError::Conflict {
                    current_revision: self.revision(),
                });
            }
            if !self.store.backend().capabilities().writable {
                return Err(self.unavailable());
            }
            let snapshot = match pending {
                Pending::Put(checkpoint) => {
                    Some(match (checkpoint.merge, &self.view.snapshot, &self.merge) {
                        (true, Some(remote), Some(merge)) => {
                            Arc::new(merge.merge(&checkpoint.value, remote))
                        }
                        _ => checkpoint.value.clone(),
                    })
                }
                Pending::Delete { .. } => None,
            };
            let operation = operation_id(self.store.backend())?;
            let mut request = match &snapshot {
                Some(value) => SaveCommitRequest::put_with_schema(
                    self.key.clone(),
                    revision,
                    operation,
                    &**value,
                    self.schema()?,
                    self.store.limits(),
                )?,
                None => SaveCommitRequest::new(
                    self.key.clone(),
                    revision,
                    operation,
                    SaveMutation::Delete,
                ),
            };
            let fingerprint = match &request.mutation {
                SaveMutation::Put(bytes) => Some(blake3::hash(bytes)),
                SaveMutation::Delete => None,
            };
            if self.verified_primary && fingerprint == self.copy_digests.0 {
                // Check storage before skipping. A different writer may have advanced the slot
                // since this manager last observed these bytes.
                match self.reload(&mut operation_id).await? {
                    Reload::Unchanged => {
                        self.queued = None;
                        return Ok(());
                    }
                    migration @ Reload::Migration(_) => next_reload = Some(migration),
                    Reload::Observed => {}
                }
                if !std::mem::take(&mut retry_conflict) {
                    return Err(SaveError::Conflict {
                        current_revision: self.revision(),
                    });
                }
                continue;
            }
            match self.io().fresh(&mut request, &mut operation_id, true).await {
                Recovery::Committed(receipt) => {
                    self.confirm(receipt, snapshot, fingerprint, None);
                    self.queued = None;
                    return Ok(());
                }
                Recovery::AwaitingReceipt { .. } | Recovery::Indeterminate { .. } => {
                    self.submission = Some(Submission::Checkpoint(Attempt {
                        request,
                        pending: self.queued.take(),
                        snapshot,
                        fingerprint,
                    }));
                }
                Recovery::DefinitivelyRejected(error @ SaveError::Conflict { .. }) => {
                    self.baseline = Baseline::Reload;
                    if matches!(self.queued, Some(Pending::Delete { .. })) {
                        let _ = self.reload(&mut operation_id).await;
                        self.queued = None;
                        return Err(error);
                    }
                    if !std::mem::take(&mut retry_conflict) {
                        return Err(error);
                    }
                }
                Recovery::DefinitivelyRejected(error) => return Err(error),
            }
        }
    }

    fn revision(&self) -> Option<SaveRevision> {
        match self.baseline {
            Baseline::Observed(revision) => revision,
            Baseline::Quarantined { revision, .. } => Some(revision),
            Baseline::Reload => None,
        }
    }

    async fn reload(
        &mut self,
        operation_id: &mut impl FnMut(&B) -> Result<SaveOperationId, SaveError>,
    ) -> Result<Reload, SaveError> {
        let loaded = self.io().load(&self.key).await;
        let raw = loaded.inspect_err(|_| {
            self.baseline = Baseline::Reload;
        })?;
        let revision = raw.as_ref().map(|slot| slot.revision);
        let primary = raw
            .as_ref()
            .and_then(|slot| slot.primary())
            .map(blake3::hash);
        let same_revision =
            !matches!(self.baseline, Baseline::Reload) && revision == self.revision();
        let same_primary = same_revision && primary == self.copy_digests.0;
        if same_primary && self.verified_primary {
            return Ok(Reload::Unchanged);
        }
        let backup = raw
            .as_ref()
            .and_then(|slot| slot.backup())
            .map(blake3::hash);
        if same_primary && backup == self.copy_digests.1 {
            return Ok(Reload::Unchanged);
        }
        self.copy_digests = (primary, backup);
        self.verified_primary = false;
        if let Some(Pending::Put(checkpoint)) = &mut self.queued {
            checkpoint.merge = true;
        }
        let mut snapshot = None;
        if let Some(raw) = raw {
            let raw = raw.with_limits(self.store.limits());
            match self
                .schema()
                .and_then(|schema| raw.decode_with_schema::<T>(true, schema))
            {
                Ok(loaded) => {
                    if loaded.recovered {
                        self.view
                            .emit(SaveLifecycleEvent::Recovered(self.key.clone()));
                    }
                    snapshot = loaded.value.map(Arc::new);
                    self.verified_primary = !loaded.recovered && primary.is_some();
                }
                Err(error) => {
                    let deleting = matches!(self.queued, Some(Pending::Delete { .. }));
                    let historical = match &error {
                        SaveError::SchemaHashMismatch => true,
                        SaveError::SchemaVersionMismatch { expected, found } => found < expected,
                        _ => false,
                    };
                    if !deleting
                        && !self.refresh_import
                        && historical
                        && let Some(migration) = &self.migration
                        && let Some(schema) = self.schema
                        && self.store.backend().capabilities().writable
                    {
                        self.baseline = Baseline::Reload;
                        let revision = raw.revision;
                        let operation = operation_id(self.store.backend())?;
                        let request = match migration {
                            MigrationPolicy::Typed(prepare) => {
                                prepare(raw, self.key.clone(), operation, schema)
                            }
                            MigrationPolicy::Chain(chain) => {
                                raw.migration_chain_request::<T>(self.key.clone(), operation, chain)
                            }
                        };
                        return match request {
                            Ok(Some(request)) => Ok(Reload::Migration(request)),
                            Ok(None) => Err(error),
                            Err(error) => {
                                self.baseline = Baseline::Quarantined {
                                    revision,
                                    message: error.to_string(),
                                };
                                Err(error)
                            }
                        };
                    }
                    self.baseline = Baseline::Quarantined {
                        revision: raw.revision,
                        message: error.to_string(),
                    };
                    return if deleting {
                        Ok(Reload::Observed)
                    } else {
                        Err(error)
                    };
                }
            }
        }
        self.baseline = Baseline::Observed(revision);
        self.view.snapshot = snapshot;
        self.view.reload_generation = self.view.reload_generation.wrapping_add(1);
        Ok(Reload::Observed)
    }

    fn record_receipt(
        &mut self,
        receipt: SaveCommitReceipt,
        migration: Option<SaveRecoverySource>,
    ) {
        if matches!(migration, Some(SaveRecoverySource::Backup(_))) {
            self.view
                .emit(SaveLifecycleEvent::Recovered(self.key.clone()));
        }
        if migration.is_some() {
            self.view
                .emit(SaveLifecycleEvent::Migrated(self.key.clone()));
        }
        self.view.emit(SaveLifecycleEvent::Committed(
            self.key.clone(),
            receipt.revision,
        ));
        self.view.receipt = Some(receipt);
        self.view.request_state = SaveRequestState::Committed(receipt);
    }

    fn confirm(
        &mut self,
        receipt: SaveCommitReceipt,
        snapshot: Option<Arc<T>>,
        primary: Option<blake3::Hash>,
        migration: Option<SaveRecoverySource>,
    ) {
        self.baseline = Baseline::Observed(Some(receipt.revision));
        self.copy_digests = (primary, None);
        self.verified_primary = primary.is_some();
        self.view.snapshot = snapshot;
        self.record_receipt(receipt, migration);
        self.pending_remote_merge = false;
    }
}

enum Reload {
    Unchanged,
    Observed,
    Migration(SaveCommitRequest),
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use nara_app::tasks::block_on;

    use super::*;
    use crate::{MemorySaveBackend, MemorySaveFault, SaveLimits};

    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "test.SessionProgress", version = 1)]
    struct Progress {
        level: u16,
    }

    #[test]
    fn migration_gap_rejects_the_queued_write_without_retrying_it() {
        #[derive(Schema)]
        #[schema(crate = "nara_reflect", id = "test.SessionProgress", version = 2)]
        struct Current {
            level: u16,
        }
        let config = SaveManagerConfig::<Current>::for_app("game", "progress")
            .unwrap()
            .with_migration_chain(crate::SaveMigrationChain::new());
        let store = SaveStore::with_backend(MemorySaveBackend::default());
        store.save("progress", &Progress { level: 1 }).unwrap();
        let mut session = Session::new(&config, store);
        session.queue(Current { level: 2 }, false);
        assert!(matches!(
            block_on(session.advance(|_| Ok(SaveOperationId(7)), false)),
            Err(SaveError::MigrationChain(crate::MigrationError::Gap { .. }))
        ));
        assert!(matches!(
            session.view.request_state,
            SaveRequestState::Rejected(_)
        ));
        assert!(!session.has_pending_write());
        assert_eq!(session.store.load::<Progress>("progress").unwrap().level, 1);
    }

    #[test]
    fn refresh_clears_only_an_opening_rejection() {
        let config = SaveManagerConfig::<Progress>::for_app("game", "progress")
            .unwrap()
            .with_limits(SaveLimits::new(0, 10).unwrap());
        let backend = MemorySaveBackend::default();
        let store = SaveStore::with_backend(backend.clone());
        block_on(store.commit_async(
            &config.slot,
            None,
            SaveOperationId(1),
            &Progress { level: 1 },
        ))
        .unwrap();
        let mut session = Session::new(&config, store);
        assert!(matches!(
            block_on(session.advance(|_| unreachable!(), false)),
            Err(SaveError::PayloadTooLarge(_))
        ));
        assert!(matches!(
            session.view.request_state,
            SaveRequestState::Rejected(_)
        ));
        backend.wipe().unwrap();
        block_on(session.advance(|_| unreachable!(), false)).unwrap();
        assert_eq!(session.view.status, SaveSlotStatus::Ready);
        assert_eq!(session.view.request_state, SaveRequestState::Idle);

        session.queue(Progress { level: 2 }, false);
        assert!(matches!(
            block_on(session.advance(|_| Ok(SaveOperationId(2)), false)),
            Err(SaveError::PayloadTooLarge(_))
        ));
        let rejection = session.view.request_state.clone();
        assert!(matches!(rejection, SaveRequestState::Rejected(_)));
        block_on(session.advance(|_| unreachable!(), true)).unwrap();
        assert_eq!(session.view.status, SaveSlotStatus::Ready);
        assert_eq!(session.view.request_state, rejection);
    }

    #[test]
    fn only_transient_version_changes_retry_a_checkpoint() {
        let config = SaveManagerConfig::<Progress>::for_app("game", "progress").unwrap();
        let backend = MemorySaveBackend::default();
        let mut session = Session::new(&config, SaveStore::with_backend(backend.clone()));
        block_on(session.advance(|_| unreachable!(), false)).unwrap();
        backend
            .fail_next_commit(MemorySaveFault::VersionChange)
            .unwrap();
        session.queue(Progress { level: 1 }, false);
        assert!(matches!(
            block_on(session.advance(|_| Ok(SaveOperationId(1)), false)),
            Err(SaveError::VersionChange)
        ));
        assert!(session.needs_retry());
        block_on(session.advance(|_| Ok(SaveOperationId(2)), false)).unwrap();
        let receipt = session.view.receipt.unwrap();
        session.queue(Progress { level: 2 }, false);
        assert!(matches!(
            block_on(session.advance(|_| Err(SaveError::UnsupportedDatabaseVersion), false)),
            Err(SaveError::UnsupportedDatabaseVersion)
        ));
        assert!(!session.needs_retry());
        assert!(!session.has_pending_write());
        assert!(matches!(
            session.view.request_state,
            SaveRequestState::Rejected(_)
        ));
        assert_eq!(session.view.receipt, Some(receipt));
        assert_eq!(session.view.snapshot.as_ref().unwrap().level, 1);
    }
}
