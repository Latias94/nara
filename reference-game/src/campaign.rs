use std::time::Duration;

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
use nara::save::{SaveError, SaveStore};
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
pub(crate) type GameSaveStore = SaveStore<nara::save::WebStorageSaveBackend>;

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
    save: Option<(GameSaveStore, &'static str)>,
}

impl Campaign {
    #[cfg(feature = "desktop")]
    pub fn persistent(store: GameSaveStore) -> Self {
        let progress = load_snapshot(&store, PROGRESS_SLOT).unwrap_or_else(|error| {
            eprintln!("Night Relay could not open its progress save: {error}");
            SaveSnapshot::default()
        });
        Self::from_snapshot(store, PROGRESS_SLOT, progress)
    }

    #[cfg(all(not(target_arch = "wasm32"), any(feature = "desktop", test)))]
    pub fn load(store: GameSaveStore, slot: &'static str) -> Result<Self, SaveError> {
        let progress = load_snapshot(&store, slot)?;
        Ok(Self::from_snapshot(store, slot, progress))
    }

    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    fn from_snapshot(store: GameSaveStore, slot: &'static str, progress: SaveSnapshot) -> Self {
        let mut campaign = Self::with_save(store, slot);
        campaign.progress = progress;
        campaign.sector = campaign.latest_unlocked();
        campaign
    }

    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    pub fn with_save(store: GameSaveStore, slot: &'static str) -> Self {
        Self {
            save: Some((store, slot)),
            ..Self::default()
        }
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
        #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
        if let Some((store, slot)) = &self.save
            && let Err(error) = store.save(slot, &self.progress)
        {
            eprintln!("Night Relay could not save progress: {error}");
        }
    }
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
fn load_snapshot(store: &GameSaveStore, slot: &str) -> Result<SaveSnapshot, SaveError> {
    match store.load_with_backup::<SaveSnapshot>(slot) {
        Ok(loaded) => {
            if loaded.recovered {
                eprintln!("Night Relay recovered progress from its backup save");
            }
            Ok(loaded.value)
        }
        Err(SaveError::NotFound(_)) => Ok(SaveSnapshot::default()),
        Err(error) => Err(error),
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
