use std::collections::{BTreeMap, btree_map::Entry};

use bevy_ecs::{
    change_detection::DetectChanges,
    message::{Message, MessageWriter},
    schedule::IntoScheduleConfigs,
    system::{Res, ResMut},
};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetEvents, AssetHandleId, AssetLoadContext, AssetLoadSet,
    AssetLoader, AssetSlotRevision, Assets, Handle, NpakEntryKind, RuntimeAssetMode,
};

use super::{CookedLocalizationError, LocaleId, Localization, LocalizationCatalog};

#[derive(Clone, Copy, Debug, Default)]
pub struct LocalizationCatalogLoader;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LocalizationCatalogLoaderError {
    #[error(transparent)]
    Cooked(#[from] CookedLocalizationError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Source(#[from] super::LocalizationSourceError),
    #[cfg(not(feature = "authoring"))]
    #[error("loading source localization catalogs requires the 'authoring' feature")]
    SourceDisabled,
}

impl AssetLoader for LocalizationCatalogLoader {
    type Asset = LocalizationCatalog;
    type Error = LocalizationCatalogLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::LocalizationCatalog)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Ok(LocalizationCatalog::from_cooked(bytes)?),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                Ok(super::LocalizationCatalogSource::from_bytes(bytes)?.into_catalog())
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(LocalizationCatalogLoaderError::SourceDisabled),
        }
    }
}

/// A change to the active locale. Catalog reloads advance the lookup revision independently.
#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub struct LocaleChanged {
    pub previous_locale: LocaleId,
    pub locale: LocaleId,
    pub revision: u64,
}

#[derive(Debug, Default)]
pub(super) struct CatalogMounts {
    handles: BTreeMap<AssetHandleId, Mount>,
    pub(super) catalogs: BTreeMap<LocaleId, LocalizationCatalog>,
    pub(super) locale_changes: Vec<LocaleChanged>,
    pub(super) emit_locale_changes: bool,
    dirty: bool,
}

#[derive(Debug)]
struct Mount {
    handle: Handle<LocalizationCatalog>,
    revision: Option<AssetSlotRevision>,
    catalog: Option<LocalizationCatalog>,
}

impl Localization {
    /// Follows a handle after asset publication, including handles that are still loading.
    /// For the same locale, the mounted catalog with the lowest handle ID takes priority.
    pub fn mount(&mut self, handle: Handle<LocalizationCatalog>) -> bool {
        let Entry::Vacant(entry) = self.mounts.handles.entry(handle.id()) else {
            return false;
        };
        entry.insert(Mount {
            handle,
            revision: None,
            catalog: None,
        });
        self.mounts.dirty = true;
        true
    }

    pub fn unmount(&mut self, handle: Handle<LocalizationCatalog>) -> bool {
        let Some(mount) = self.mounts.handles.remove(&handle.id()) else {
            return false;
        };
        if mount.catalog.is_some() {
            self.rebuild_mounted_catalogs();
        }
        true
    }

    fn refresh_mounts(&mut self, assets: &Assets<LocalizationCatalog>) {
        self.mounts.dirty = false;
        let mut catalogs_changed = false;
        for mount in self.mounts.handles.values_mut() {
            let revision = assets.slot_revision(mount.handle);
            if mount.revision.as_ref() != Some(&revision) {
                mount.revision = Some(revision);
                let previous =
                    std::mem::replace(&mut mount.catalog, assets.get(mount.handle).cloned());
                catalogs_changed |= previous.is_some() || mount.catalog.is_some();
            }
        }
        if catalogs_changed {
            self.rebuild_mounted_catalogs();
        }
    }

    fn rebuild_mounted_catalogs(&mut self) {
        let mut catalogs = BTreeMap::new();
        for catalog in self
            .mounts
            .handles
            .values()
            .filter_map(|mount| mount.catalog.as_ref())
        {
            catalogs
                .entry(catalog.locale().clone())
                .or_insert_with(|| catalog.clone());
        }
        if catalogs != self.mounts.catalogs {
            self.mounts.catalogs = catalogs;
            self.bump_revision();
        }
    }
}

pub const LOCALIZATION_PLUGIN_ID: PluginId = PluginId::new("nara.localization");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(LOCALIZATION_PLUGIN_ID, PluginCategory::Asset)
        .requires_plugins(&[ASSET_PLUGIN_ID]);

/// Installs the catalog loader, lookup resource and post-publication synchronization.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalizationPlugin;

impl Plugin for LocalizationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_asset_loader(LocalizationCatalogLoader)?
            .init_resource::<Localization>()?
            .add_message::<LocaleChanged>()?
            .add_systems(
                CoreStage::TaskUpdate,
                sync_localization.after(AssetLoadSet::Publish),
            )?;
        app.world_mut()?
            .resource_mut::<Localization>()
            .mounts
            .emit_locale_changes = true;
        Ok(())
    }
}

fn sync_localization(
    assets: Res<Assets<LocalizationCatalog>>,
    events: Res<AssetEvents>,
    mut localization: ResMut<Localization>,
    mut changes: MessageWriter<LocaleChanged>,
) {
    // Slot identity also detects direct Assets edits and changes whose events were drained.
    if localization.mounts.dirty || assets.is_changed() || events.is_changed() {
        localization.refresh_mounts(&assets);
    }
    if !localization.mounts.locale_changes.is_empty() {
        changes.write_batch(localization.mounts.locale_changes.drain(..));
    }
}
