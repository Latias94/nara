use super::*;

impl<B: SaveBackend> SaveStore<B> {
    pub fn export_verified_blocking<T: Schema>(
        &self,
        key: &SaveSlotKey,
    ) -> Result<VerifiedExport<T>, SaveError> {
        match self.backend.load_slot_blocking(key)? {
            Some(slot) => slot.with_limits(self.limits).into_verified_export(),
            None => Ok(VerifiedExport::Empty { revision: None }),
        }
    }
}

#[derive(Debug)]
pub(super) struct Reservation(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

struct Lease<'a> {
    slots: &'a Mutex<BTreeMap<SaveSlotKey, Arc<turn::Slot>>>,
    key: SaveSlotKey,
    slot: Option<Arc<turn::Slot>>,
}
impl Lease<'_> {
    async fn acquire(&self) -> turn::Turn<'_> {
        self.slot.as_ref().expect("live lease").acquire().await
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        // Release the reference inside the same lock as the last-user check.
        drop(self.slot.take());
        let slot = &slots[&self.key];
        if Arc::strong_count(slot) == 1 && slot.releasable(false) {
            slots.remove(&self.key);
        }
    }
}

impl<B: SaveBackend + Sync> SaveStore<B> {
    /// The blocking convenience methods remember the baseline of their last successful load
    /// or commit on this store. Without a baseline, `save` can only create a new slot.
    /// After an indeterminate write they recover or retry the original request before a new write.
    pub fn save<T: Schema>(&self, slot: &str, value: &T) -> Result<SaveCommitReceipt, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        self.save_key(key, value, false)
    }

    /// Writes a snapshot, observing storage first if this store has no baseline for `slot`.
    /// Concurrent changes after the observation still produce a CAS conflict.
    pub fn overwrite<T: Schema>(
        &self,
        slot: &str,
        value: &T,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.save_key(SaveSlotKey::new(slot)?, value, true)
    }

    fn save_key<T: Schema>(
        &self,
        key: SaveSlotKey,
        value: &T,
        observe_if_unknown: bool,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.blocking_write(key, observe_if_unknown, |key, revision| {
            SaveCommitRequest::put_with_limits(
                key,
                revision,
                SaveOperationId::generate()?,
                value,
                self.limits,
            )
        })
    }

    /// Blocks on a commit using an explicit baseline and operation ID.
    pub fn commit<T: Schema>(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let request = SaveCommitRequest::put_with_limits(
            key.clone(),
            expected_revision,
            operation_id,
            value,
            self.limits,
        )?;
        self.backend.commit_blocking(request)
    }

    /// Reads and validates the primary snapshot.
    pub fn load<T: Schema>(&self, slot: &str) -> Result<T, SaveError> {
        self.blocking_load(slot, false).map(|loaded| loaded.value)
    }

    /// Reads a snapshot, falling back to the backup if the primary is missing or corrupt.
    pub fn load_with_backup<T: Schema>(&self, slot: &str) -> Result<LoadedSave<T>, SaveError> {
        self.blocking_load(slot, true)
    }

    /// Publishes a tombstone using the blocking session's baseline.
    pub fn delete(&self, slot: &str) -> Result<SaveCommitReceipt, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        self.blocking_write(key, false, |key, revision| {
            Ok(SaveCommitRequest::new(
                key,
                revision,
                SaveOperationId::generate()?,
                SaveMutation::Delete,
            ))
        })
    }

    fn blocking_load<T: Schema>(
        &self,
        slot: &str,
        recover: bool,
    ) -> Result<LoadedSave<T>, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let baseline = self.slot_baseline(&key)?;
        crate::wait_for_io(async {
            let mut turn = baseline.acquire().await;
            let baseline = &mut turn.value;
            let io = CommitIo::new(&self.backend, self.backend.supports_direct_blocking());
            let loaded = match io.load(&key).await? {
                Some(raw) => self.decode_registered(&raw.with_limits(self.limits), recover)?,
                None => self.missing(),
            };
            baseline.revision = loaded.revision;
            loaded.require_value(&key)
        })
    }

    /// End a blocking CAS session, including a revision-zero or tombstone observation.
    /// A subsequent save is create-only until a new load. Active and unresolved slots
    /// cannot be released. At most 4096 sessions and 8 replay payloads can be resident.
    pub fn release_baseline(&self, slot: &str) -> Result<(), SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let mut slots = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        if let Some(slot) = slots.get(&key)
            && (Arc::strong_count(slot) != 1 || !slot.releasable(true))
        {
            return Err(SaveError::SlotBusy);
        }
        slots.remove(&key);
        Ok(())
    }

    fn slot_baseline(&self, key: &SaveSlotKey) -> Result<Lease<'_>, SaveError> {
        let mut slots = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        if slots.len() >= 4096 && !slots.contains_key(key) {
            return Err(SaveError::BaselineLimit);
        }
        Ok(Lease {
            slots: &self.blocking_baselines,
            key: key.clone(),
            slot: Some(slots.entry(key.clone()).or_default().clone()),
        })
    }

    fn existing_baseline(&self, slot: &str) -> Result<Option<Lease<'_>>, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let slots = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        Ok(slots.get(&key).map(|slot| Lease {
            slots: &self.blocking_baselines,
            key,
            slot: Some(slot.clone()),
        }))
    }

    /// Wait for the current turn and inspect its retained identity and last failure without I/O.
    pub fn pending_operation(
        &self,
        slot: &str,
    ) -> Result<Option<(SaveOperationId, SaveRecoveryCause)>, SaveError> {
        let Some(lease) = self.existing_baseline(slot)? else {
            return Ok(None);
        };
        Ok(crate::wait_for_io(async {
            let turn = lease.acquire().await;
            turn.value
                .unresolved
                .as_ref()
                .map(|(request, _, cause)| (request.operation_id, *cause))
        }))
    }

    /// Resolve a retained request without submitting a successor or reserving another slot.
    pub fn recover_pending(&self, slot: &str) -> Result<Option<SaveCommitReceipt>, SaveError> {
        let Some(lease) = self.existing_baseline(slot)? else {
            return Ok(None);
        };
        crate::wait_for_io(async {
            let mut turn = lease.acquire().await;
            if turn.value.unresolved.is_none() {
                return Ok(None);
            }
            self.recover_baseline(&mut turn.value).await.map(Some)
        })
    }

    fn blocking_write(
        &self,
        key: SaveSlotKey,
        observe_if_unknown: bool,
        request: impl FnOnce(SaveSlotKey, Option<SaveRevision>) -> Result<SaveCommitRequest, SaveError>
        + Send,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let baseline = self.slot_baseline(&key)?;
        crate::wait_for_io(async {
            let mut turn = baseline.acquire().await;
            let baseline = &mut turn.value;
            let io = CommitIo::new(&self.backend, self.backend.supports_direct_blocking());
            if observe_if_unknown
                && baseline.revision.is_none()
                && baseline.unresolved.is_none()
                && let Some(raw) = io.load(&key).await?
            {
                baseline.revision = Some(raw.revision);
            }
            if baseline.unresolved.is_some() {
                self.recover_baseline(baseline).await?;
            }
            // Reserve before submitting. No uncertain commit can be evicted by a later write.
            use std::sync::atomic::Ordering::Relaxed;
            let count = self.reservations.get_or_init(Default::default);
            count
                .try_update(Relaxed, Relaxed, |n| (n < 8).then_some(n + 1))
                .map_err(|_| SaveError::RecoveryLimit)?;
            let reservation = Reservation(count.clone());
            // Turn restores this entry on unwind. Collision retries mutate the retained ID in place.
            let request = request(key, baseline.revision)?;
            let (request, _, _) = baseline.unresolved.insert((
                request,
                reservation,
                SaveRecoveryCause::AwaitingReceipt,
            ));
            let decision = io
                .fresh(request, |_| SaveOperationId::generate(), false)
                .await;
            if matches!(
                decision,
                Recovery::AwaitingReceipt { .. } | Recovery::Indeterminate { .. }
            ) {
                return self.recover_baseline(baseline).await;
            }
            baseline.unresolved = None;
            let receipt = decision.into_result()?;
            baseline.revision = Some(receipt.revision);
            Ok(receipt)
        })
    }

    async fn recover_baseline(
        &self,
        baseline: &mut BlockingBaseline,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let (request, _, cause) = baseline.unresolved.as_mut().expect("pending save request");
        let decision = CommitIo::new(&self.backend, self.backend.supports_direct_blocking())
            .resume(request, true)
            .await;
        match &decision {
            Recovery::Committed(receipt) => {
                let latest = match baseline.revision {
                    Some(observed)
                        if observed.incarnation == receipt.revision.incarnation
                            && observed.revision > receipt.revision.revision =>
                    {
                        observed
                    }
                    Some(observed) if observed.incarnation != receipt.revision.incarnation => {
                        observed
                    }
                    _ => receipt.revision,
                };
                *baseline = BlockingBaseline::confirmed(latest);
            }
            Recovery::DefinitivelyRejected(_) => baseline.unresolved = None,
            _ => *cause = decision.cause(),
        }
        decision.into_result()
    }
}

#[test]
fn blocking_residency_preserves_observed_incarnations_and_bounds_probes() {
    use crate::{MemorySaveBackend, memory_tests::Progress};
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let value = Progress { checkpoint: 1 };
    for i in 0..4096 {
        let key = format!("slot{i}");
        assert!(matches!(
            store.load::<Progress>(&key),
            Err(SaveError::NotFound(_))
        ));
    }
    assert!(matches!(
        store.load::<Progress>("overflow"),
        Err(SaveError::BaselineLimit)
    ));
    store.backend().wipe().unwrap();
    assert!(matches!(
        store.save("slot0", &value),
        Err(SaveError::Conflict { .. })
    ));
    for i in 0..4096 {
        store.release_baseline(&format!("slot{i}")).unwrap();
    }
    for i in 0..2048 {
        let key = format!("deleted{i}");
        store.delete(&key).unwrap();
        assert!(matches!(
            store.load::<Progress>(&key),
            Err(SaveError::NotFound(_))
        ));
        store.release_baseline(&key).unwrap();
        let lease = store
            .slot_baseline(&SaveSlotKey::new(&key).unwrap())
            .unwrap();
        assert!(matches!(
            store.release_baseline(&key),
            Err(SaveError::SlotBusy)
        ));
        drop(lease);
        assert!(store.blocking_baselines.lock().unwrap().is_empty());
    }
}
