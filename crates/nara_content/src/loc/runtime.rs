use std::{
    cmp::Reverse,
    collections::{BTreeMap, btree_map::Entry},
};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetEvents, AssetHandleId, AssetLoadContext, AssetLoadSet,
    AssetLoader, AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle, NpakEntryKind,
    RuntimeAssetMode,
};
use nara_ecs::{DetectChanges, IntoScheduleConfigs, Message, MessageWriter, Res, ResMut};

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
    priority: i32,
    product_ref: Option<AssetProductRef>,
    revision: Option<AssetSlotRevision>,
    catalog: Option<LocalizationCatalog>,
}

impl CatalogMounts {
    pub(super) fn unload_locale(&mut self, locale: &LocaleId) -> bool {
        if self.catalogs.remove(locale).is_none() {
            return false;
        }
        self.handles.retain(|_, mount| {
            mount
                .catalog
                .as_ref()
                .is_none_or(|catalog| catalog.locale() != locale)
        });
        true
    }
}

impl Localization {
    /// Follows a handle after asset publication, including handles that are still loading.
    /// Equivalent to [`Self::mount_with_priority`] with priority `0`.
    pub fn mount(&mut self, handle: Handle<LocalizationCatalog>) -> bool {
        self.mount_with_priority(handle, 0)
    }

    /// Follows a handle after asset publication with an explicit conflict-resolution priority.
    ///
    /// For the same locale, higher `priority` wins; ties resolve deterministically by stable
    /// [`AssetProductRef`] order (product-backed assets ahead of anonymous in-memory handles),
    /// falling back to [`AssetHandleId`] only for anonymous handles with equal priority.
    pub fn mount_with_priority(
        &mut self,
        handle: Handle<LocalizationCatalog>,
        priority: i32,
    ) -> bool {
        let Entry::Vacant(entry) = self.mounts.handles.entry(handle.id()) else {
            return false;
        };
        entry.insert(Mount {
            handle,
            priority,
            product_ref: None,
            revision: None,
            catalog: None,
        });
        self.mounts.dirty = true;
        true
    }

    /// Updates the conflict-resolution priority of an already-mounted handle.
    pub fn set_mount_priority(
        &mut self,
        handle: Handle<LocalizationCatalog>,
        priority: i32,
    ) -> bool {
        let Some(mount) = self.mounts.handles.get_mut(&handle.id()) else {
            return false;
        };
        if mount.priority != priority {
            mount.priority = priority;
            self.mounts.dirty = true;
            if mount.catalog.is_some() {
                self.rebuild_mounted_catalogs();
            }
        }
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

    fn refresh_mounts(
        &mut self,
        assets: &Assets<LocalizationCatalog>,
        server: Option<&AssetServer>,
    ) {
        self.mounts.dirty = false;
        let mut catalogs_changed = false;
        for mount in self.mounts.handles.values_mut() {
            let product_ref = server.and_then(|server| server.product(mount.handle.id()));
            if mount.product_ref != product_ref {
                mount.product_ref = product_ref;
                catalogs_changed |= mount.catalog.is_some();
            }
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
        let mut ordered: Vec<_> = self
            .mounts
            .handles
            .iter()
            .filter_map(|(&id, mount)| Some((id, mount, mount.catalog.as_ref()?)))
            .collect();
        ordered.sort_by_key(|&(id, mount, _)| {
            (
                Reverse(mount.priority),
                mount.product_ref.is_none(),
                mount.product_ref,
                id,
            )
        });
        let mut catalogs = BTreeMap::new();
        for (_, _, catalog) in ordered {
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
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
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
                sync_localization.in_set(AssetLoadSet::Refresh),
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
    server: Option<Res<AssetServer>>,
    events: Res<AssetEvents>,
    mut cursor: nara_ecs::Local<u64>,
    mut localization: ResMut<Localization>,
    mut changes: MessageWriter<LocaleChanged>,
) {
    // Slot identity also detects direct Assets edits and changes whose events were drained.
    let relevant = events.any_since(&mut cursor, |id| {
        localization.mounts.handles.contains_key(&id)
    });
    if localization.mounts.dirty || assets.is_changed() || relevant {
        localization.refresh_mounts(&assets, server.as_deref());
    }
    if !localization.mounts.locale_changes.is_empty() {
        changes.write_batch(localization.mounts.locale_changes.drain(..));
    }
}
