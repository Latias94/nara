use std::time::Duration;

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
use nara::save::SaveError;
use nara::{
    asset::{AssetEvents, AssetProductRef, AssetStates, ImportedProductId, RuntimeAssetMode},
    core::UuidIdError,
    ecs::{Mut, bevy_ecs::error::Result as SystemResult},
    prelude::*,
};
#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
use nara::{
    save::{FileSaveBackend, SaveBackend, SaveOperationId, SaveRevision, SaveSlotKey, SaveStore},
    tasks::block_on,
};

use crate::simulation::{bind_arena, validate_arena};

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
pub(crate) const ARRIVAL_AUDIO: &str = "0193f100-2222-7000-8000-000000000003";
#[cfg(feature = "desktop")]
pub(crate) const PROGRESS_SLOT: &str = "progress";

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
pub(crate) type GameSaveStore = SaveStore<FileSaveBackend>;
#[cfg(all(target_arch = "wasm32", feature = "desktop"))]
pub(crate) type GameSaveStore = crate::desktop::web::WebSaveStore;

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

#[derive(Clone, Copy, Component, Debug, Default, PartialEq, Eq, Schema)]
#[schema(id = "night-relay.SaveSnapshot", version = 1)]
pub(crate) struct SaveSnapshot {
    pub sector_one_best_ms: Option<u64>,
    pub sector_two_best_ms: Option<u64>,
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
impl SaveSnapshot {
    fn merge_bests(&mut self, saved: Self) {
        let best = |local: Option<u64>, remote: Option<u64>| local.into_iter().chain(remote).min();
        self.sector_one_best_ms = best(self.sector_one_best_ms, saved.sector_one_best_ms);
        self.sector_two_best_ms = best(self.sector_two_best_ms, saved.sector_two_best_ms);
    }
}

#[cfg(all(feature = "desktop", any(test, target_arch = "wasm32")))]
impl SaveSnapshot {
    pub(crate) fn retry_web_conflict<B: nara::save::SaveBackend>(
        &mut self,
        slot: &crate::desktop::web_save_slot::WebSaveSlot<B>,
        submit: impl FnOnce(&Self) -> Result<(), SaveError>,
    ) -> Result<bool, SaveError> {
        let Some(latest) = slot.take_conflict::<Self>()? else {
            return Ok(false);
        };
        let before = *self;
        self.merge_bests(latest.value.unwrap_or_default());
        let needs_write = latest.recovered || latest.value != Some(*self);
        if needs_write {
            submit(self)?;
        }
        Ok(needs_write || *self != before)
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
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    save: Option<CampaignSave<FileSaveBackend>>,
    #[cfg(all(target_arch = "wasm32", feature = "desktop"))]
    save: Option<GameSaveStore>,
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
struct CampaignSave<B> {
    store: SaveStore<B>,
    key: SaveSlotKey,
    revision: Option<SaveRevision>,
    // The revision stays at the attempt's baseline while its receipt is unresolved.
    unresolved: Option<SaveOperationId>,
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
impl<B: SaveBackend> CampaignSave<B> {
    fn load(store: SaveStore<B>, slot: &str) -> Result<(Self, SaveSnapshot), SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let mut save = Self {
            store,
            key,
            revision: None,
            unresolved: None,
        };
        let mut progress = SaveSnapshot::default();
        save.reload(&mut progress)?;
        Ok((save, progress))
    }

    fn checkpoint(&mut self, progress: &mut SaveSnapshot) -> Result<(), SaveError> {
        match self.reconcile() {
            Ok(()) => {}
            Err(SaveError::Conflict { .. }) => self.reload(progress)?,
            Err(error) => return Err(error),
        }
        // Bound synchronous work when several desktop processes are writing the slot.
        match self.write(progress) {
            Err(SaveError::Conflict { .. }) => {
                self.reload(progress)?;
                self.write(progress)
            }
            result => result,
        }
    }

    fn write(&mut self, progress: &SaveSnapshot) -> Result<(), SaveError> {
        let operation_id = SaveOperationId::generate()?;
        match self
            .store
            .commit(&self.key, self.revision, operation_id, progress)
        {
            Ok(receipt) => self.revision = Some(receipt.revision),
            Err(SaveError::Indeterminate { .. } | SaveError::OperationAlreadyCommitted(_)) => {
                self.unresolved = Some(operation_id);
                self.reconcile()?;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn reconcile(&mut self) -> Result<(), SaveError> {
        if let Some(operation_id) = self.unresolved {
            let receipt = block_on(self.store.recover_commit_async(
                &self.key,
                self.revision,
                operation_id,
            ))?;
            self.revision = Some(receipt.revision);
            self.unresolved = None;
        }
        Ok(())
    }

    fn reload(&mut self, progress: &mut SaveSnapshot) -> Result<(), SaveError> {
        let snapshot = block_on(self.store.load_async::<SaveSnapshot>(&self.key))?;
        if snapshot.recovered {
            eprintln!("Night Relay recovered progress from its backup save");
        }
        progress.merge_bests(snapshot.value.unwrap_or_default());
        self.revision = snapshot.revision;
        self.unresolved = None;
        Ok(())
    }
}

impl Campaign {
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    pub fn load(store: GameSaveStore, slot: &str) -> Result<Self, SaveError> {
        let (save, progress) = CampaignSave::load(store, slot)?;
        let mut campaign = Self {
            progress,
            save: Some(save),
            ..Self::default()
        };
        campaign.sector = campaign.latest_unlocked();
        Ok(campaign)
    }

    #[cfg(all(target_arch = "wasm32", feature = "desktop"))]
    pub(crate) fn restore_web(&mut self, store: GameSaveStore, snapshot: SaveSnapshot) {
        self.progress.merge_bests(snapshot);
        self.save = Some(store);
        if self.progress != snapshot
            && let Err(error) = self.save_web_checkpoint()
        {
            eprintln!("Night Relay could not save recovered progress: {error}");
        }
    }

    #[cfg(all(target_arch = "wasm32", feature = "desktop"))]
    pub(crate) fn retry_web_checkpoint(&mut self, recovery_due: bool) -> Result<bool, SaveError> {
        let Some(store) = &self.save else {
            return Ok(false);
        };
        store.retry_recovery(recovery_due)?;
        self.progress.retry_web_conflict(store, |merged| {
            store.save(PROGRESS_SLOT, merged).map(|_| ())
        })
    }

    #[cfg(all(target_arch = "wasm32", feature = "desktop"))]
    fn save_web_checkpoint(&mut self) -> Result<(), SaveError> {
        if !self.retry_web_checkpoint(false)?
            && let Some(store) = &self.save
        {
            store.save(PROGRESS_SLOT, &self.progress)?;
        }
        Ok(())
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

    pub fn clear(&mut self, elapsed: Duration) {
        let best = match self.sector {
            Sector::One => &mut self.progress.sector_one_best_ms,
            Sector::Two => &mut self.progress.sector_two_best_ms,
        };
        let millis = elapsed.as_millis() as u64;
        if best.is_none_or(|previous| millis < previous) {
            *best = Some(millis);
        }
        #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
        if let Some(save) = &mut self.save
            && let Err(error) = save.checkpoint(&mut self.progress)
        {
            eprintln!("Night Relay could not save progress: {error}");
        }
        #[cfg(all(target_arch = "wasm32", feature = "desktop"))]
        if let Err(error) = self.save_web_checkpoint() {
            eprintln!("Night Relay could not save progress: {error}");
        }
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
        let product = AssetProductRef::new(id.into(), ImportedProductId::PRIMARY)?;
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
    use nara::save::{MemorySaveBackend, MemorySaveFault};

    use super::*;

    #[test]
    fn desktop_progress_merges_bests_and_retries_a_stale_revision() {
        let backend = MemorySaveBackend::default();
        let (mut save, mut progress) =
            CampaignSave::load(SaveStore::with_backend(backend.clone()), "progress").unwrap();
        let remote = SaveStore::with_backend(backend);
        let remote_progress = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: Some(8_000),
        };
        let remote_commit = remote
            .commit(
                &save.key,
                save.revision,
                SaveOperationId(1),
                &remote_progress,
            )
            .unwrap();

        progress.sector_one_best_ms = Some(4_000);
        save.checkpoint(&mut progress).unwrap();
        let expected = SaveSnapshot {
            sector_one_best_ms: Some(4_000),
            ..remote_progress
        };
        let loaded = block_on(remote.load_async::<SaveSnapshot>(&save.key)).unwrap();
        assert_eq!(loaded.value, Some(expected));
        assert_eq!(progress, expected);
        assert_eq!(loaded.revision, save.revision);
        assert_eq!(
            loaded.revision.unwrap().revision,
            remote_commit.revision.revision + 1
        );
    }

    #[test]
    fn desktop_progress_recovers_after_its_indeterminate_receipt_is_evicted() {
        let backend = MemorySaveBackend::default();
        let (mut save, mut progress) =
            CampaignSave::load(SaveStore::with_backend(backend.clone()), "progress").unwrap();
        progress.sector_one_best_ms = Some(4_000);
        let remote = SaveStore::with_backend(backend.clone());
        let operation_id = SaveOperationId(1);
        backend
            .fail_next_commit(MemorySaveFault::LoseReceiptAfterCommit)
            .unwrap();
        assert!(matches!(
            save.store.commit(&save.key, save.revision, operation_id, &progress),
            Err(SaveError::Indeterminate { operation_id: id }) if id == operation_id
        ));
        save.unresolved = Some(operation_id);
        let mut revision = block_on(remote.inspect_operation_async(&save.key, operation_id))
            .unwrap()
            .unwrap()
            .revision;
        let remote_progress = SaveSnapshot {
            sector_one_best_ms: Some(5_000),
            sector_two_best_ms: Some(8_000),
        };
        // Sixteen subsequent commits evict the original receipt.
        for id in 2..=17 {
            revision = remote
                .commit(
                    &save.key,
                    Some(revision),
                    SaveOperationId(id),
                    &remote_progress,
                )
                .unwrap()
                .revision;
        }
        assert!(
            block_on(remote.inspect_operation_async(&save.key, operation_id))
                .unwrap()
                .is_none()
        );

        save.checkpoint(&mut progress).unwrap();
        let loaded = block_on(remote.load_async::<SaveSnapshot>(&save.key)).unwrap();
        assert_eq!(
            loaded.value,
            Some(SaveSnapshot {
                sector_one_best_ms: Some(4_000),
                ..remote_progress
            })
        );
        assert_eq!(loaded.revision.unwrap().revision, revision.revision + 1);
        assert_eq!(loaded.revision, save.revision);
        assert!(save.unresolved.is_none());
    }
}
