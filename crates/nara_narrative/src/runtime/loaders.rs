use crate::{
    dialogue::DialogueGraphAsset, digest::ContentDigest, quest::QuestCatalogAsset,
    wire::NarrativeCodecError,
};
use nara_app::{App, CoreStage, FixedSimulation, PluginError};
use nara_asset::{
    ASSET_PLUGIN_ID, Asset, AssetAppExt, AssetLoadContext, AssetLoadSet, AssetLoader,
    AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle, NpakEntryKind,
    RuntimeAssetMode,
};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, not, resource_exists};
use std::collections::BTreeMap;
use thiserror::Error;

/// Errors returned by [`DialogueGraphLoader`] and [`QuestCatalogLoader`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NarrativeAssetLoaderError {
    #[error(transparent)]
    Cooked(#[from] NarrativeCodecError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Source(#[from] crate::authoring::NarrativeSourceError),
    #[error("loading authored narrative source files requires the 'authoring' feature")]
    SourceDisabled,
}

/// Async asset loader for cooked `NDLG v1` (and optionally authored `.dialogue.ron`) dialogue graphs.
#[derive(Clone, Copy, Debug, Default)]
pub struct DialogueGraphLoader;

impl AssetLoader for DialogueGraphLoader {
    type Asset = DialogueGraphAsset;
    type Error = NarrativeAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Dialogue)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Ok(DialogueGraphAsset::from_cooked(bytes)?),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                Ok(crate::authoring::DialogueGraphSource::from_bytes(bytes)?.into_asset())
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(NarrativeAssetLoaderError::SourceDisabled),
        }
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous.content_digest() == candidate.content_digest()
    }
}

/// Async asset loader for cooked `NQST v1` (and optionally authored `.quest.ron`) quest catalogs.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuestCatalogLoader;

impl AssetLoader for QuestCatalogLoader {
    type Asset = QuestCatalogAsset;
    type Error = NarrativeAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Quest)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Ok(QuestCatalogAsset::from_cooked(bytes)?),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                Ok(crate::authoring::QuestCatalogSource::from_bytes(bytes)?.into_asset())
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(NarrativeAssetLoaderError::SourceDisabled),
        }
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous.content_digest() == candidate.content_digest()
    }
}

/// Deterministic read-only library of resident narrative assets keyed by stable [`AssetProductRef`].
///
/// Outside fixed simulation, mounted handles from `Assets<DialogueGraphAsset>` /
/// `Assets<QuestCatalogAsset>` sync into this library on `CoreStage::TaskUpdate`. Headless and
/// rollback fixtures can populate this library directly before starting fixed ticks.
#[derive(Debug, Default, Resource)]
pub struct NarrativeAssetLibrary {
    dialogues: NarrativeAssets<DialogueGraphAsset>,
    quests: NarrativeAssets<QuestCatalogAsset>,
}

#[derive(Debug)]
struct NarrativeAssets<T> {
    resident: BTreeMap<AssetProductRef, T>,
    mounts: BTreeMap<AssetProductRef, Handle<T>>,
    revision: Option<AssetSlotRevision>,
    dirty: bool,
}

impl<T> Default for NarrativeAssets<T> {
    fn default() -> Self {
        Self {
            resident: BTreeMap::new(),
            mounts: BTreeMap::new(),
            revision: None,
            dirty: false,
        }
    }
}

impl<T: Asset + Clone> NarrativeAssets<T> {
    fn insert(&mut self, product: AssetProductRef, asset: T) {
        self.mounts.remove(&product);
        self.resident.insert(product, asset);
    }

    fn mount(&mut self, product: AssetProductRef, handle: Handle<T>) {
        if self.mounts.insert(product, handle) != Some(handle) {
            self.resident.remove(&product);
            self.dirty = true;
        }
    }

    fn unmount(&mut self, product: AssetProductRef) -> bool {
        if self.mounts.remove(&product).is_none() {
            return false;
        }
        self.resident.remove(&product);
        true
    }

    fn needs_sync(&self, assets: Option<&Assets<T>>) -> bool {
        !self.mounts.is_empty()
            && (self.dirty || self.revision != assets.map(Assets::store_revision))
    }

    fn sync(&mut self, assets: Option<&Assets<T>>, digest: fn(&T) -> ContentDigest) {
        for (&product, &handle) in &self.mounts {
            let Some(asset) = assets.and_then(|store| store.get(handle)) else {
                self.resident.remove(&product);
                continue;
            };
            if self.resident.get(&product).map(digest) != Some(digest(asset)) {
                self.resident.insert(product, asset.clone());
            }
        }
        self.revision = assets.map(Assets::store_revision);
        self.dirty = false;
    }
}

impl NarrativeAssetLibrary {
    pub fn insert_dialogue(&mut self, product: AssetProductRef, graph: DialogueGraphAsset) {
        self.dialogues.insert(product, graph);
    }

    pub fn insert_quest_catalog(&mut self, product: AssetProductRef, catalog: QuestCatalogAsset) {
        self.quests.insert(product, catalog);
    }

    pub fn mount_dialogue(&mut self, product: AssetProductRef, handle: Handle<DialogueGraphAsset>) {
        self.dialogues.mount(product, handle);
    }

    pub fn mount_quest_catalog(
        &mut self,
        product: AssetProductRef,
        handle: Handle<QuestCatalogAsset>,
    ) {
        self.quests.mount(product, handle);
    }

    /// Drops the handle and its resident copy. Directly inserted graphs are unaffected.
    pub fn unmount_dialogue(&mut self, product: AssetProductRef) -> bool {
        self.dialogues.unmount(product)
    }

    /// Drops the handle and its resident copy. Directly inserted catalogs are unaffected.
    pub fn unmount_quest_catalog(&mut self, product: AssetProductRef) -> bool {
        self.quests.unmount(product)
    }

    #[must_use]
    pub fn dialogue(&self, product: AssetProductRef) -> Option<&DialogueGraphAsset> {
        self.dialogues.resident.get(&product)
    }

    #[must_use]
    pub fn quest_catalog(&self, product: AssetProductRef) -> Option<&QuestCatalogAsset> {
        self.quests.resident.get(&product)
    }

    #[must_use]
    pub fn quest_catalog_by_id(
        &self,
        catalog_id: &str,
    ) -> Option<(AssetProductRef, &QuestCatalogAsset)> {
        self.quest_catalogs()
            .find(|(_, catalog)| catalog.catalog_id() == catalog_id)
    }

    pub fn quest_catalogs(&self) -> impl Iterator<Item = (AssetProductRef, &QuestCatalogAsset)> {
        self.quests
            .resident
            .iter()
            .map(|(&product, catalog)| (product, catalog))
    }
}
#[derive(Resource)]
struct NarrativeAssetSyncInstalled;

pub(super) fn register_loaders_and_sync(app: &mut App) -> Result<(), PluginError> {
    if !app.has_plugin(ASSET_PLUGIN_ID) {
        return Ok(());
    }
    ensure_loader(app, DialogueGraphLoader)?;
    ensure_loader(app, QuestCatalogLoader)?;
    if !app
        .world()
        .contains_resource::<NarrativeAssetSyncInstalled>()
    {
        app.insert_resource(NarrativeAssetSyncInstalled)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            sync_narrative_assets
                .in_set(AssetLoadSet::Refresh)
                .run_if(not(resource_exists::<FixedSimulation>)),
        )?;
    }
    Ok(())
}

fn ensure_loader<L: AssetLoader>(app: &mut App, loader: L) -> Result<(), PluginError> {
    if !app
        .world()
        .get_resource::<AssetServer>()
        .is_some_and(|server| server.loader_registry().contains::<L::Asset>())
    {
        app.register_asset_loader(loader)?;
    }
    Ok(())
}

fn sync_narrative_assets(
    dialogues: Option<Res<Assets<DialogueGraphAsset>>>,
    quests: Option<Res<Assets<QuestCatalogAsset>>>,
    mut library: ResMut<NarrativeAssetLibrary>,
) {
    if library.dialogues.needs_sync(dialogues.as_deref()) {
        library
            .dialogues
            .sync(dialogues.as_deref(), DialogueGraphAsset::content_digest);
    }
    if library.quests.needs_sync(quests.as_deref()) {
        library
            .quests
            .sync(quests.as_deref(), QuestCatalogAsset::content_digest);
    }
}
