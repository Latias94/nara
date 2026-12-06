use std::time::Duration;

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
use nara::save::{SaveError, SaveOperationId, SaveRevision, SaveSlotKey, SaveStore};
use nara::{
    asset::{AssetEvents, AssetProductRef, AssetStates, ImportedProductId, RuntimeAssetMode},
    core::UuidIdError,
    ecs::{Mut, bevy_ecs::error::Result as SystemResult},
    prelude::*,
};

use crate::simulation::{bind_arena, validate_arena};

#[cfg(any(all(feature = "desktop", not(target_arch = "wasm32")), test))]
pub(crate) const ARRIVAL_AUDIO: &str = "0193f100-2222-7000-8000-000000000003";
#[cfg(feature = "desktop")]
pub(crate) const PROGRESS_SLOT: &str = "progress";

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
pub(crate) type GameSaveStore = SaveStore<nara::save::FileSaveBackend>;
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

#[cfg(all(target_arch = "wasm32", feature = "desktop"))]
impl SaveSnapshot {
    fn merge_bests(&mut self, saved: Self) {
        let best = |local: Option<u64>, remote: Option<u64>| local.into_iter().chain(remote).min();
        self.sector_one_best_ms = best(self.sector_one_best_ms, saved.sector_one_best_ms);
        self.sector_two_best_ms = best(self.sector_two_best_ms, saved.sector_two_best_ms);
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
    save: Option<CampaignSave>,
    #[cfg(all(target_arch = "wasm32", feature = "desktop"))]
    save: Option<GameSaveStore>,
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
struct CampaignSave {
    store: GameSaveStore,
    key: SaveSlotKey,
    revision: Option<SaveRevision>,
    unresolved: Option<SaveOperationId>,
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
impl CampaignSave {
    fn checkpoint(&mut self, progress: &SaveSnapshot) -> Result<(), SaveError> {
        self.reconcile()?;
        let operation_id = SaveOperationId::generate()?;
        match self
            .store
            .commit(&self.key, self.revision, operation_id, progress)
        {
            Ok(receipt) => self.revision = Some(receipt.revision),
            Err(SaveError::Indeterminate { .. }) => {
                self.unresolved = Some(operation_id);
                self.reconcile()?;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn reconcile(&mut self) -> Result<(), SaveError> {
        if let Some(operation_id) = self.unresolved {
            let receipt =
                nara::tasks::block_on(self.store.inspect_operation_async(&self.key, operation_id))?
                    .ok_or(SaveError::Indeterminate { operation_id })?;
            self.revision = Some(receipt.revision);
            self.unresolved = None;
        }
        Ok(())
    }
}

impl Campaign {
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    pub fn load(store: GameSaveStore, slot: &str) -> Result<Self, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let snapshot = nara::tasks::block_on(store.load_async::<SaveSnapshot>(&key))?;
        if snapshot.recovered {
            eprintln!("Night Relay recovered progress from its backup save");
        }
        let mut campaign = Self {
            progress: snapshot.value.unwrap_or_default(),
            save: Some(CampaignSave {
                store,
                key,
                revision: snapshot.revision,
                unresolved: None,
            }),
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
    fn save_web_checkpoint(&mut self) -> Result<(), nara::save::SaveError> {
        let Some(store) = &self.save else {
            return Ok(());
        };
        if let Some(latest) = store.take_conflict::<SaveSnapshot>()?
            && let Some(latest) = latest.value
        {
            self.progress.merge_bests(latest);
        }
        store.save(PROGRESS_SLOT, &self.progress)?;
        Ok(())
    }

    #[cfg(any(feature = "desktop", test))]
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
            && let Err(error) = save.checkpoint(&self.progress)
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
