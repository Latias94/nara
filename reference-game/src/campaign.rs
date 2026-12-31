use std::time::Duration;

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
use nara::save::prelude::*;
use nara::{
    asset::{AssetEvents, AssetProductRef, AssetStates, RuntimeAssetMode},
    core::UuidIdError,
    ecs::{Mut, bevy_ecs::error::Result as SystemResult},
    prelude::*,
};

use crate::simulation::{bind_arena, validate_arena};

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
pub(crate) const ARRIVAL_AUDIO: &str = "0193f100-2222-7000-8000-000000000003";
#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
pub(crate) const PROGRESS_SLOT: &str = "progress";
#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
pub(crate) const SAVE_APP: &str = "night-relay";

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
pub(crate) fn save_config<T>(slot: &str) -> Result<SaveManagerConfig<T>, SaveError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        SaveManagerConfig::for_app(SAVE_APP, slot)
    }
    #[cfg(target_arch = "wasm32")]
    {
        const PROJECT_ID: &str = "93ed26c5-a753-4c36-a39f-a17f33201102";
        let project = PROJECT_ID
            .parse()
            .map_err(|_| SaveError::InvalidAppId(PROJECT_ID.into()))?;
        Ok(SaveManagerConfig::new(project, SaveSlotKey::new(slot)?))
    }
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
pub(crate) fn progress_config(slot: &str) -> Result<SaveManagerConfig<SaveSnapshot>, SaveError> {
    Ok(save_config(slot)?
        .with_merge(|local: &SaveSnapshot, remote: &SaveSnapshot| local.merged(*remote)))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Sector {
    #[default]
    One,
    Two,
}

impl Sector {
    pub fn asset(self) -> Result<AssetId, UuidIdError> {
        match self {
            Self::One => "01a219c4-2965-7297-b503-da50fb749023",
            Self::Two => "0193f100-2222-7000-8000-000000000002",
        }
        .parse()
    }

    pub const fn number(self) -> u8 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[schema(id = "night-relay.SaveSnapshot", version = 1)]
pub(crate) struct SaveSnapshot {
    pub sector_one_best_ms: Option<u64>,
    pub sector_two_best_ms: Option<u64>,
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
impl SaveSnapshot {
    fn merged(self, saved: Self) -> Self {
        let best = |local: Option<u64>, remote: Option<u64>| local.into_iter().chain(remote).min();
        Self {
            sector_one_best_ms: best(self.sector_one_best_ms, saved.sector_one_best_ms),
            sector_two_best_ms: best(self.sector_two_best_ms, saved.sector_two_best_ms),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingSector {
    pub instance: SceneInstanceId,
    pub sector: Sector,
}

#[derive(Default, Resource)]
pub(crate) struct Campaign {
    pub sector: Sector,
    pub pending: Option<PendingSector>,
    pub switch_failure: Option<String>,
    pub progress: SaveSnapshot,
    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    pub(crate) save: Option<ManagedSaveSlot<SaveSnapshot>>,
    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    pub(crate) checkpoint_pending: bool,
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    pub(crate) save_notice: Option<&'static str>,
}

impl Campaign {
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    pub fn load(store: SaveStore<FileSaveBackend>, slot: &str) -> Result<Self, SaveError> {
        let save = ManagedSaveSlot::with_store_blocking(progress_config(slot)?, store);
        if let SaveSlotStatus::Error(error) = save.status() {
            eprintln!("Night Relay could not load progress: {error}");
        }
        let mut campaign = Self {
            progress: save.snapshot().copied().unwrap_or_default(),
            save: Some(save),
            ..Self::default()
        };
        campaign.refresh_save_notice();
        campaign.sector = campaign.latest_unlocked();
        Ok(campaign)
    }

    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    pub fn save_notice(&self) -> Option<&'static str> {
        self.save_notice
    }

    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    fn refresh_save_notice(&mut self) {
        let Some(save) = &self.save else {
            return;
        };
        self.save_notice = match (save.request_state(), save.status()) {
            (SaveRequestState::Rejected(_), _) | (_, SaveSlotStatus::ReadOnly(_)) => {
                Some("Progress not saved.")
            }
            (SaveRequestState::Retrying { .. }, _) | (_, SaveSlotStatus::Error(_)) => {
                Some("Retrying save…")
            }
            (_, SaveSlotStatus::Ready) if !save.has_pending_write() => None,
            _ => self.save_notice,
        };
    }

    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    pub(crate) fn poll_save(&mut self, delta: Duration) -> bool {
        let Some(save) = &mut self.save else {
            return false;
        };
        save.poll(delta);
        let before = self.progress;
        if let Some(saved) = save.snapshot() {
            self.progress = self.progress.merged(*saved);
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.refresh_save_notice();
        self.progress != before
    }

    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    pub(crate) const fn latest_unlocked(&self) -> Sector {
        if self.progress.sector_one_best_ms.is_some() {
            Sector::Two
        } else {
            Sector::One
        }
    }

    pub(crate) fn request_sector(
        &mut self,
        scenes: &mut SceneManager,
        sector: Sector,
    ) -> Result<Option<PendingSector>, UuidIdError> {
        if self.pending.is_some() {
            return Ok(None);
        }
        let instance = scenes.switch_scene_validated(sector.asset()?, validate_arena);
        let pending = PendingSector { instance, sector };
        self.pending = Some(pending);
        self.switch_failure = None;
        Ok(Some(pending))
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn retry_save(&mut self) {
        // A quota rejection is terminal for the request. The best times remain live.
        self.checkpoint_pending = true;
        self.checkpoint();
    }

    pub fn clear(&mut self, elapsed: Duration) {
        let best = match self.sector {
            Sector::One => &mut self.progress.sector_one_best_ms,
            Sector::Two => &mut self.progress.sector_two_best_ms,
        };
        let millis = elapsed.as_millis() as u64;
        if best.is_none_or(|previous| millis < previous) {
            *best = Some(millis);
        }
        #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
        {
            self.checkpoint_pending = true;
        }
    }

    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    pub(crate) fn checkpoint(&mut self) {
        if std::mem::take(&mut self.checkpoint_pending)
            && let Some(save) = &mut self.save
        {
            let result = save.checkpoint(self.progress);
            if let Err(error) = &result {
                eprintln!("Night Relay could not save progress: {error}");
            }
            if let Some(saved) = save.snapshot() {
                self.progress = self.progress.merged(*saved);
            }
            #[cfg(not(target_arch = "wasm32"))]
            if result.is_err() {
                self.save_notice = Some("Progress not saved.");
            } else {
                self.refresh_save_notice();
            }
        }
    }

    #[cfg(all(
        test,
        feature = "simulation",
        feature = "source",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn flush_save_blocking(&mut self) {
        if let Some(save) = &mut self.save {
            let _ = save.flush_blocking();
            if let Some(saved) = save.snapshot() {
                self.progress = self.progress.merged(*saved);
            }
        }
    }
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
pub(crate) fn checkpoint_progress(campaign: Option<ResMut<Campaign>>) {
    if let Some(mut campaign) = campaign {
        campaign.checkpoint();
    }
}

pub(crate) fn resolve_switch(world: &mut World) -> SystemResult {
    let Some(PendingSector { instance, sector }) = world
        .get_resource::<Campaign>()
        .and_then(|campaign| campaign.pending)
    else {
        return Ok(());
    };
    let manager = world.resource::<SceneManager>();
    match manager.state(instance) {
        None => finish_failure(world, sector, "the scene request was cancelled".into()),
        Some(SceneLoadState::Failed(message)) => {
            let message = message.to_string();
            world.resource_mut::<SceneManager>().despawn_scene(instance);
            finish_failure(world, sector, message);
            discard_rejected_source_scene(world, sector.asset()?)?;
        }
        Some(_) if manager.main_instance() == Some(instance) => {
            bind_arena(world, instance, true)?;
            let mut campaign = world.resource_mut::<Campaign>();
            campaign.sector = sector;
            campaign.pending = None;
        }
        Some(_) => {}
    }
    Ok(())
}

fn finish_failure(world: &mut World, sector: Sector, cause: String) {
    let message = format!("Could not enter Sector {}: {cause}", sector.number());
    eprintln!("Night Relay: {message}");
    let mut campaign = world.resource_mut::<Campaign>();
    campaign.pending = None;
    campaign.switch_failure = Some(message);
}

fn discard_rejected_source_scene(world: &mut World, id: AssetId) -> SystemResult {
    if world
        .get_resource::<RuntimeAssetSource>()
        .is_some_and(|source| source.backend().mode() == RuntimeAssetMode::Source)
    {
        let product = AssetProductRef::primary(id);
        if let Some(handle) = world.resource::<AssetServer>().get_product_handle(product) {
            // The next attempt must read the edited scene from disk even if it has the same UUID.
            world.resource_scope(|world, mut scenes: Mut<Assets<SceneAsset>>| {
                world.resource_scope(|world, mut states: Mut<AssetStates>| {
                    scenes.remove_with_state(
                        handle,
                        &mut states,
                        &mut world.resource_mut::<AssetEvents>(),
                    )
                })
            })?;
        }
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use nara::{
        save::{
            LoadedSaveSlot, MemorySaveBackend, MemorySaveFault, SaveCapabilities,
            SaveCommitRequest, SaveFuture, SaveOperationId,
        },
        tasks::block_on,
    };

    use super::*;

    #[test]
    fn desktop_save_notice_clears_after_a_blocked_checkpoint_recovers() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("saves");
        let mut campaign = Campaign::load(SaveStore::in_dir(&directory), "progress").unwrap();
        assert_eq!(campaign.save_notice(), None);

        // A regular file prevents the backend from creating the slot directory.
        std::fs::write(&directory, b"blocked").unwrap();
        campaign.clear(Duration::from_secs(4));
        campaign.checkpoint();
        assert!(campaign.save.as_mut().unwrap().flush_blocking().is_err());
        campaign.poll_save(Duration::ZERO);
        assert_eq!(campaign.save_notice(), Some("Retrying save…"));
        assert!(campaign.save.as_ref().unwrap().has_pending_write());

        std::fs::remove_file(&directory).unwrap();
        campaign.poll_save(Duration::from_secs(1));
        campaign.save.as_mut().unwrap().flush_blocking().unwrap();
        campaign.poll_save(Duration::ZERO);
        assert_eq!(campaign.save_notice(), None);
        assert_eq!(
            campaign.save.as_ref().unwrap().snapshot(),
            Some(&campaign.progress)
        );
    }

    #[test]
    fn rejected_checkpoint_does_not_promise_a_retry() {
        let root = tempfile::tempdir().unwrap();
        let config = progress_config("progress")
            .unwrap()
            .with_limits(SaveLimits::new(0, 0).unwrap());
        let slot = ManagedSaveSlot::with_store_blocking(config, SaveStore::in_dir(root.path()));
        let mut campaign = Campaign {
            save: Some(slot),
            ..Default::default()
        };
        campaign.clear(Duration::from_secs(4));
        campaign.checkpoint();
        assert!(campaign.save.as_mut().unwrap().flush_blocking().is_err());
        campaign.poll_save(Duration::from_secs(1));
        assert_eq!(campaign.save_notice(), Some("Progress not saved."));
        assert!(!campaign.save.as_ref().unwrap().has_pending_write());
    }

    #[test]
    fn desktop_progress_merges_bests_and_retries_a_stale_revision() {
        let backend = MemorySaveBackend::default();
        let config = progress_config("progress").unwrap();
        let mut slot = ManagedSaveSlot::with_store_blocking(
            config.clone(),
            SaveStore::with_backend(backend.clone()),
        );
        let remote = SaveStore::with_backend(backend);
        let remote_progress = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: Some(8_000),
        };
        let remote_commit = remote
            .commit(&config.slot, None, SaveOperationId(1), &remote_progress)
            .unwrap();
        slot.checkpoint_blocking(SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            sector_two_best_ms: None,
        })
        .unwrap();
        let expected = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            ..remote_progress
        };
        let loaded = block_on(remote.load_async::<SaveSnapshot>(&config.slot)).unwrap();
        assert_eq!(loaded.value, Some(expected));
        assert_eq!(slot.snapshot(), Some(&expected));
        assert_eq!(
            loaded.revision,
            slot.last_receipt().map(|receipt| receipt.revision)
        );
        assert_eq!(
            loaded.revision.unwrap().revision,
            remote_commit.revision.revision + 1
        );
    }

    #[test]
    fn progress_recovers_lost_receipts_and_retries_in_unscaled_time() {
        let backend = MemorySaveBackend::default();
        let config = progress_config("progress").unwrap();
        let mut slot = ManagedSaveSlot::with_store_blocking(
            config.clone(),
            SaveStore::with_backend(backend.clone()),
        );
        let local = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            sector_two_best_ms: None,
        };
        backend
            .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
            .unwrap();
        slot.checkpoint_blocking(local).unwrap();
        let first = slot.last_receipt().unwrap();
        backend.fail_next_commit(MemorySaveFault::Blocked).unwrap();
        let next = SaveSnapshot {
            sector_two_best_ms: Some(7_000),
            ..local
        };
        assert!(slot.checkpoint_blocking(next).is_err());
        assert_eq!(slot.snapshot(), Some(&local));
        assert_eq!(slot.last_receipt(), Some(first));
        slot.poll(Duration::from_secs(1));
        slot.flush_blocking().unwrap();
        assert_eq!(slot.snapshot(), Some(&next));
        assert_eq!(
            slot.last_receipt().unwrap().revision.revision,
            first.revision.revision + 1
        );
    }

    #[test]
    fn progress_merge_keeps_the_fastest_result_for_each_sector() {
        let local = SaveSnapshot {
            sector_one_best_ms: Some(2_000),
            sector_two_best_ms: Some(9_000),
        };
        let remote = SaveSnapshot {
            sector_one_best_ms: Some(3_000),
            sector_two_best_ms: Some(8_000),
        };
        let expected = SaveSnapshot {
            sector_one_best_ms: local.sector_one_best_ms,
            sector_two_best_ms: remote.sector_two_best_ms,
        };
        assert_eq!(local.merged(remote), expected);
        assert_eq!(remote.merged(local), expected);
        assert_eq!(local.merged(SaveSnapshot::default()), local);
    }

    #[test]
    fn progress_replays_an_unpublished_write_and_retries_a_transient_abort() {
        let backend = MemorySaveBackend::default();
        let config = progress_config("progress").unwrap();
        let store = SaveStore::with_backend(backend.clone());
        let mut slot = ManagedSaveSlot::with_store_blocking(
            config.clone(),
            SaveStore::with_backend(backend.clone()),
        );
        for (index, fault) in [MemorySaveFault::Indeterminate, MemorySaveFault::Abort]
            .into_iter()
            .enumerate()
        {
            let progress = SaveSnapshot {
                sector_one_best_ms: Some(5_000 - index as u64 * 100),
                sector_two_best_ms: (index > 0).then_some(7_500),
            };
            backend.fail_next_commit(fault).unwrap();
            slot.checkpoint_blocking(progress).unwrap();
            assert_eq!(slot.status(), &SaveSlotStatus::Ready);
            let receipt = slot.last_receipt().unwrap();
            assert_eq!(receipt.revision.revision, index as u64 + 1);
            assert_eq!(
                store.load::<SaveSnapshot>(config.slot.as_str()).unwrap(),
                progress
            );
        }
    }

    struct DelayedRecovery {
        memory: MemorySaveBackend,
        blocked: Arc<AtomicBool>,
    }

    impl SaveBackend for DelayedRecovery {
        fn capabilities(&self) -> SaveCapabilities {
            self.memory.capabilities()
        }

        fn load_slot<'a>(
            &'a self,
            key: &'a SaveSlotKey,
        ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
            self.memory.load_slot(key)
        }

        fn commit(
            &self,
            request: SaveCommitRequest,
        ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
            self.memory.commit(request)
        }

        fn inspect_operation<'a>(
            &'a self,
            key: &'a SaveSlotKey,
            id: SaveOperationId,
        ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
            if self.blocked.load(Ordering::Relaxed) {
                return Box::pin(async { Err(SaveError::Blocked) });
            }
            self.memory.inspect_operation(key, id)
        }
    }

    #[test]
    fn progress_rebases_after_a_lost_receipt_is_evicted() {
        let memory = MemorySaveBackend::default();
        let blocked = Arc::new(AtomicBool::new(true));
        let config = progress_config("progress").unwrap();
        let mut slot = ManagedSaveSlot::with_store_blocking(
            config.clone(),
            SaveStore::with_backend(DelayedRecovery {
                memory: memory.clone(),
                blocked: blocked.clone(),
            }),
        );
        let local = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            sector_two_best_ms: None,
        };
        memory
            .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
            .unwrap();
        assert!(matches!(
            slot.checkpoint_blocking(local),
            Err(SaveError::Blocked)
        ));
        assert!(slot.last_receipt().is_none());

        let store = SaveStore::with_backend(memory);
        assert_eq!(
            store.load::<SaveSnapshot>(config.slot.as_str()).unwrap(),
            local
        );
        let remote = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: Some(8_000),
        };
        for _ in 0..16 {
            store.save(config.slot.as_str(), &remote).unwrap();
        }
        blocked.store(false, Ordering::Relaxed);
        slot.poll(Duration::from_secs(1));
        slot.flush_blocking().unwrap();
        let loaded = block_on(store.load_async::<SaveSnapshot>(&config.slot)).unwrap();
        assert_eq!(loaded.value, Some(local.merged(remote)));
        assert_eq!(slot.status(), &SaveSlotStatus::Ready);
        assert_eq!(loaded.revision, slot.last_receipt().map(|r| r.revision));
        assert_eq!(loaded.revision.unwrap().revision, 18);
    }

    #[test]
    fn progress_recovers_an_unpublished_write_before_saving_a_newer_checkpoint() {
        let memory = MemorySaveBackend::default();
        let blocked = Arc::new(AtomicBool::new(true));
        let config = progress_config("progress").unwrap();
        let mut slot = ManagedSaveSlot::with_store_blocking(
            config.clone(),
            SaveStore::with_backend(DelayedRecovery {
                memory: memory.clone(),
                blocked: blocked.clone(),
            }),
        );
        memory
            .fail_next_commit(MemorySaveFault::Indeterminate)
            .unwrap();
        let first = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: None,
        };
        assert!(matches!(
            slot.checkpoint_blocking(first),
            Err(SaveError::Blocked)
        ));
        assert!(slot.last_receipt().is_none());

        let latest = SaveSnapshot {
            sector_one_best_ms: Some(4_200),
            sector_two_best_ms: Some(7_500),
        };
        blocked.store(false, Ordering::Relaxed);
        slot.checkpoint_blocking(latest).unwrap();
        let store = SaveStore::with_backend(memory);
        let loaded = block_on(store.load_async::<SaveSnapshot>(&config.slot)).unwrap();
        assert_eq!(loaded.value, Some(latest));
        assert_eq!(slot.status(), &SaveSlotStatus::Ready);
        assert_eq!(loaded.revision, slot.last_receipt().map(|r| r.revision));
        assert_eq!(loaded.revision.unwrap().revision, 2);
    }

    #[test]
    fn progress_preserves_an_invalid_revision_until_a_remote_writer_repairs_it() {
        #[derive(Schema)]
        #[schema(id = "night-relay.WrongProgressSchema", version = 1)]
        struct WrongSchema {
            label: String,
        }

        let backend = MemorySaveBackend::default();
        let config = progress_config("progress").unwrap();
        let store = SaveStore::with_backend(backend.clone());
        let key = config.slot.as_str();
        store
            .save(
                key,
                &SaveSnapshot {
                    sector_one_best_ms: Some(6_000),
                    sector_two_best_ms: None,
                },
            )
            .unwrap();
        let mut slot =
            ManagedSaveSlot::with_store_blocking(config.clone(), SaveStore::with_backend(backend));
        let invalid = WrongSchema {
            label: "invalid".into(),
        };
        store.save(key, &invalid).unwrap();
        let corrupt = store.save(key, &invalid).unwrap();
        let edited = SaveSnapshot {
            sector_one_best_ms: Some(4_500),
            sector_two_best_ms: None,
        };
        assert!(slot.checkpoint_blocking(edited).is_err());
        slot.poll(Duration::from_secs(1));
        let _ = slot.flush_blocking();
        assert!(matches!(slot.status(), SaveSlotStatus::Error(_)));
        assert!(slot.last_receipt().is_none());
        assert_eq!(
            block_on(store.load_async::<WrongSchema>(&config.slot))
                .unwrap()
                .revision,
            Some(corrupt.revision)
        );
        let repaired = SaveSnapshot {
            sector_one_best_ms: Some(5_500),
            sector_two_best_ms: Some(8_100),
        };
        let receipt = store.save(key, &repaired).unwrap();
        slot.poll(Duration::from_secs(1));
        slot.flush_blocking().unwrap();
        assert_eq!(slot.status(), &SaveSlotStatus::Ready);
        assert_eq!(slot.snapshot(), Some(&edited.merged(repaired)));
        assert_eq!(
            slot.last_receipt().unwrap().revision.revision,
            receipt.revision.revision + 1
        );
    }

    #[test]
    fn progress_skips_an_extra_commit_when_the_remote_snapshot_has_better_times() {
        let backend = MemorySaveBackend::default();
        let config = progress_config("progress").unwrap();
        let store = SaveStore::with_backend(backend.clone());
        let key = config.slot.as_str();
        let baseline = SaveSnapshot {
            sector_one_best_ms: Some(6_000),
            sector_two_best_ms: Some(9_000),
        };
        store.save(key, &baseline).unwrap();
        let mut slot =
            ManagedSaveSlot::with_store_blocking(config.clone(), SaveStore::with_backend(backend));
        let better = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            sector_two_best_ms: Some(7_000),
        };
        let remote = store.save(key, &better).unwrap();
        slot.checkpoint_blocking(SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            ..baseline
        })
        .unwrap();
        assert_eq!(slot.status(), &SaveSlotStatus::Ready);
        assert_eq!(slot.snapshot(), Some(&better));
        assert!(slot.last_receipt().is_none());
        assert_eq!(
            block_on(store.load_async::<SaveSnapshot>(&config.slot))
                .unwrap()
                .revision,
            Some(remote.revision)
        );
    }
}
