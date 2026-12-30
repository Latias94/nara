use std::sync::Arc;

use nara_reflect::Schema;

use super::{
    ManagedImportRequest, ManagedImportStatus, PrepareMigration, SaveLifecycleEvent,
    SaveManagerConfig, SaveMerge, SaveRequestState, SaveSlotStatus,
};
use crate::{
    SaveBackend, SaveCommitReceipt, SaveCommitRequest, SaveError, SaveMutation, SaveOperationId,
    SaveRecoverySource, SaveRevision, SaveSlotKey, SaveStore, wire::SaveSchema,
};

pub(super) struct SaveView<T> {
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

pub(super) fn is_terminal_write_error(error: &SaveError) -> bool {
    matches!(
        error,
        SaveError::PermissionDenied
            | SaveError::UnsupportedDatabaseVersion
            | SaveError::QuotaExceeded
            | SaveError::InvalidSlot(_)
            | SaveError::InvalidAppId(_)
            | SaveError::WrongNamespace { .. }
            | SaveError::PayloadTooLarge(_)
            | SaveError::ContainerTooLarge(_)
            | SaveError::ElementBudgetExceeded { .. }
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

enum Import<T> {
    Validate(ManagedImportRequest),
    Observe(SaveCommitRequest, Arc<T>, blake3::Hash),
    Recover(SaveCommitRequest, Arc<T>, blake3::Hash),
}

pub(super) struct Session<T, B> {
    pub(super) store: SaveStore<B>,
    pub(super) view: SaveView<T>,
    pub(super) key: SaveSlotKey,
    schema: Option<SaveSchema>,
    merge: Option<Arc<dyn SaveMerge<T>>>,
    migration: Option<Arc<PrepareMigration>>,
    baseline: Baseline,
    opening_rejected: bool,
    pub(super) unsupported_database_version: bool,
    copy_digests: (Option<blake3::Hash>, Option<blake3::Hash>),
    verified_primary: bool,
    queued: Option<Pending<T>>,
    unresolved: Option<Attempt<T>>,
    import: Option<Import<T>>,
    import_checked: bool,
    pub(super) refresh_import: bool,
    pending_remote_merge: bool,
    read_only_reason: Option<String>,
    #[cfg(any(unix, windows))]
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
            unresolved: None,
            import: None,
            import_checked: false,
            refresh_import: false,
            pending_remote_merge: false,
            read_only_reason: None,
            #[cfg(any(unix, windows))]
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
    pub(super) fn set_read_only_reason(&mut self, reason: Option<String>) {
        self.read_only_reason = reason;
    }

    pub(super) fn queue(&mut self, value: T, merge: bool) {
        let needs_merge =
            |pending: &Pending<T>| matches!(pending, Pending::Put(checkpoint) if checkpoint.merge);
        let merge = merge
            || self.pending_remote_merge
            || self.queued.as_ref().is_some_and(needs_merge)
            || self
                .unresolved
                .as_ref()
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
        if self.unsupported_database_version {
            return false;
        }
        self.import.is_some()
            || !matches!(self.baseline, Baseline::Observed(_))
            || self.unresolved.is_some()
            || (self.store.backend().capabilities().writable && self.queued.is_some())
    }

    pub(super) fn has_pending_write(&self) -> bool {
        self.import.is_some() || self.queued.is_some() || self.unresolved.is_some()
    }

    pub(super) fn begin_import(&mut self, request: ManagedImportRequest) -> Result<(), SaveError> {
        if self.unsupported_database_version {
            return Err(SaveError::UnsupportedDatabaseVersion);
        }
        let super::ManagedImportPolicy::RequireUnchanged = request.policy;
        if !self.store.backend().capabilities().writable {
            return Err(SaveError::PermissionDenied);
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
        self.import = Some(Import::Validate(request));
        Ok(())
    }

    pub(super) fn retry_import(&mut self, id: SaveOperationId) -> Result<(), SaveError> {
        if self.unsupported_database_version {
            return Err(SaveError::UnsupportedDatabaseVersion);
        }
        if !matches!(&self.import,Some(Import::Observe(request,..)) if request.operation_id==id) {
            return Err(SaveError::SlotBusy);
        }
        if let Some(Import::Observe(request, value, digest)) = self.import.take() {
            self.import = Some(Import::Recover(request, value, digest));
        }
        Ok(())
    }
    pub(super) fn indeterminate(&self) -> bool {
        (self.unsupported_database_version && self.has_pending_write())
            || (self.import_checked && matches!(self.import, Some(Import::Observe(..))))
    }
    pub(super) fn needs_receipt_check(&self) -> bool {
        !self.import_checked && matches!(self.import, Some(Import::Observe(..)))
    }
    #[cfg(any(unix, windows))]
    pub(super) fn is_write_request(&self) -> bool {
        self.has_pending_write() && !matches!(self.import, Some(Import::Observe(..)))
    }

    // Automatic polls only observe. An explicit recovery may resubmit the exact
    // validated request once under the original revision and operation ID.
    async fn advance_import(&mut self, import: Import<T>) -> Result<(), SaveError> {
        self.import_checked = matches!(import, Import::Observe(..));
        let recovering = matches!(import, Import::Recover(..));
        let observing = matches!(import, Import::Observe(..)) || recovering;
        let (request, value, digest) = match import {
            Import::Validate(input) => {
                let digest = blake3::hash(&input.bytes);
                let (request, value) = SaveCommitRequest::verified_import::<T>(
                    self.key.clone(),
                    input.expected_revision,
                    input.operation_id,
                    input.bytes,
                    self.store.limits(),
                )?;
                (request, Arc::new(value), digest)
            }
            Import::Observe(request, value, digest) | Import::Recover(request, value, digest) => {
                (request, value, digest)
            }
        };
        let id = request.operation_id;
        let expected = request.expected_revision;
        let result = {
            let asynchronous = async {
                if recovering {
                    self.store.recover_request(&request).await
                } else if observing {
                    self.store
                        .recover_commit_async(&self.key, expected, id)
                        .await
                } else {
                    self.store.backend().commit(request.clone()).await
                }
            };
            #[cfg(any(unix, windows))]
            let result = if self.direct_blocking {
                if recovering {
                    self.store.recover_request_blocking(&request)
                } else if observing {
                    self.store.recover_commit_blocking(&self.key, expected, id)
                } else {
                    self.store.backend().commit_blocking(request.clone())
                }
            } else {
                asynchronous.await
            };
            #[cfg(not(any(unix, windows)))]
            let result = asynchronous.await;
            result
        };
        match result {
            Ok(receipt) => {
                self.confirm(receipt, Some(value), Some(digest), None);
                // A recovered receipt may predate another writer's current revision.
                self.refresh_import = true;
                self.view.import = Some((id, ManagedImportStatus::Committed(receipt)));
                Ok(())
            }
            Err(error) => {
                if matches!(
                    error,
                    SaveError::Indeterminate { .. }
                        | SaveError::ReceiptPresentButUnconfirmed { .. }
                ) || (observing && !matches!(error, SaveError::Conflict { .. }))
                {
                    self.import = Some(Import::Observe(request, value, digest));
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
        let had_write = self.has_pending_write();
        if had_write {
            self.opening_rejected = false;
        }
        let previous_receipt = self.view.receipt;
        let result = if let Some(import) = self.import.take() {
            let id = self.view.import.as_ref().expect("admitted import").0;
            let result = self.advance_import(import).await;
            if let Err(error) = &result {
                let status = match error {
                    SaveError::Conflict { current_revision } => {
                        self.refresh_import = true;
                        ManagedImportStatus::Conflict(*current_revision)
                    }
                    _ if self.import.is_some() => ManagedImportStatus::Indeterminate,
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
        self.view.capabilities = Some(self.store.backend().capabilities());
        // Keep the original decode error visible while the quarantined revision is unchanged.
        self.view.status = match (&result, &self.baseline) {
            (
                Ok(()) | Err(SaveError::Quarantined { .. }),
                Baseline::Quarantined { message, .. },
            ) => SaveSlotStatus::Error(message.clone()),
            (Ok(()), _) if self.store.backend().capabilities().writable => SaveSlotStatus::Ready,
            (Ok(()), _) => SaveSlotStatus::ReadOnly(
                self.read_only_reason
                    .clone()
                    .unwrap_or_else(|| "Save storage is read-only.".into()),
            ),
            (Err(SaveError::PermissionDenied), _) if let Some(reason) = &self.read_only_reason => {
                SaveSlotStatus::ReadOnly(reason.clone())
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
                    if !self.has_pending_write() || (terminal && self.import.is_none()) {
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
            if let Some(attempt) = &self.unresolved {
                let recovered = {
                    #[cfg(any(unix, windows))]
                    if self.direct_blocking {
                        self.store.recover_request_blocking(&attempt.request)
                    } else {
                        self.store.recover_request(&attempt.request).await
                    }
                    #[cfg(not(any(unix, windows)))]
                    {
                        self.store.recover_request(&attempt.request).await
                    }
                };
                match recovered {
                    Ok(receipt) => {
                        let migration = attempt
                            .request
                            .migration_evidence
                            .as_ref()
                            .map(|evidence| evidence.source);
                        self.confirm(
                            receipt,
                            attempt.snapshot.clone(),
                            attempt.fingerprint,
                            migration,
                        );
                        // A receipt proves that our request committed, even if another writer
                        // has already advanced the slot.
                        refresh = true;
                    }
                    Err(error @ SaveError::Conflict { .. }) => {
                        let delete = matches!(attempt.pending, Some(Pending::Delete { .. }));
                        if let Some(Attempt {
                            pending: Some(pending @ Pending::Put(_)),
                            ..
                        }) = self.unresolved.take()
                        {
                            self.queued.get_or_insert(pending);
                        }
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
                        match self.commit_fresh(&mut request, &mut operation_id).await {
                            Ok(receipt) => {
                                self.record_receipt(
                                    receipt,
                                    request
                                        .migration_evidence
                                        .as_ref()
                                        .map(|evidence| evidence.source),
                                );
                                self.baseline = Baseline::Reload;
                            }
                            Err(SaveError::Indeterminate { .. }) => {
                                self.unresolved = Some(Attempt {
                                    request,
                                    pending: None,
                                    snapshot: self.view.snapshot.clone(),
                                    fingerprint: None,
                                });
                            }
                            Err(error) => return Err(error),
                        }
                        continue;
                    }
                    Reload::Unchanged | Reload::Observed => {}
                }
            }
            let Some(pending) = self.queued.as_ref() else {
                return Ok(());
            };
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
                return Err(SaveError::PermissionDenied);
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
            match self.commit_fresh(&mut request, &mut operation_id).await {
                Ok(receipt) => {
                    self.confirm(receipt, snapshot, fingerprint, None);
                    self.queued = None;
                    return Ok(());
                }
                Err(SaveError::Indeterminate { .. }) => {
                    self.unresolved = Some(Attempt {
                        request,
                        pending: self.queued.take(),
                        snapshot,
                        fingerprint,
                    });
                }
                Err(error @ SaveError::Conflict { .. }) => {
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
                Err(error) => return Err(error),
            }
        }
    }

    // A receipt for a fresh ID belongs to another writer. Only unresolved attempts
    // have evidence of a previous submission of this exact mutation.
    async fn commit_fresh(
        &self,
        request: &mut SaveCommitRequest,
        next: &mut impl FnMut(&B) -> Result<SaveOperationId, SaveError>,
    ) -> Result<SaveCommitReceipt, SaveError> {
        for _ in 0..crate::store::ID_RETRIES {
            match self.commit(request).await {
                Err(SaveError::OperationAlreadyCommitted(_)) => {
                    request.operation_id = next(self.store.backend())?
                }
                result => return result,
            }
        }
        self.commit(request).await
    }

    async fn commit(&self, request: &SaveCommitRequest) -> Result<SaveCommitReceipt, SaveError> {
        #[cfg(any(unix, windows))]
        if self.direct_blocking {
            return match self.store.backend().commit_blocking(request.clone()) {
                Err(SaveError::Aborted) => self.store.backend().commit_blocking(request.clone()),
                result => result,
            };
        }
        match self.store.backend().commit(request.clone()).await {
            Err(SaveError::Aborted) => self.store.backend().commit(request.clone()).await,
            result => result,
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
        let loaded = {
            #[cfg(any(unix, windows))]
            if self.direct_blocking {
                self.store.backend().load_slot_blocking(&self.key)
            } else {
                self.store.backend().load_slot(&self.key).await
            }
            #[cfg(not(any(unix, windows)))]
            {
                self.store.backend().load_slot(&self.key).await
            }
        };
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
                        return match migration(
                            raw,
                            self.key.clone(),
                            operation_id(self.store.backend())?,
                            schema,
                        ) {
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
        if migration == Some(SaveRecoverySource::Backup) {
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
        self.unresolved = None;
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
