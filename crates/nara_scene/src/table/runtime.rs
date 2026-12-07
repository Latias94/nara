use std::{
    any::{Any, TypeId},
    collections::{BTreeMap, BTreeSet},
};

use bevy_ecs::{
    change_detection::DetectChanges,
    message::{Message, MessageWriter},
    resource::Resource,
    schedule::IntoScheduleConfigs,
    system::{Res, ResMut},
};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetDependencyEdge, AssetDependencyKind, AssetEvents,
    AssetLoadContext, AssetLoadSet, AssetLoader, AssetSlotRevision, Assets, Handle, NpakEntryKind,
    RuntimeAssetMode,
};

use super::{
    CookedDataTableError, DataTableAsset, DataTableError, TableKeyType, TableRow, TypedDataTable,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct DataTableAssetLoader;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DataTableAssetLoaderError {
    #[error(transparent)]
    Cooked(#[from] CookedDataTableError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Source(#[from] super::DataTableSourceError),
    #[cfg(not(feature = "authoring"))]
    #[error("loading source data tables requires the 'authoring' feature")]
    SourceDisabled,
}

impl AssetLoader for DataTableAssetLoader {
    type Asset = DataTableAsset;
    type Error = DataTableAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::DataTable)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        let table = match context.mode() {
            RuntimeAssetMode::Cooked => DataTableAsset::from_cooked(bytes)?,
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => super::DataTableSource::from_bytes(bytes)?.into_table(),
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => return Err(DataTableAssetLoaderError::SourceDisabled),
        };
        for &dependency in table.asset_dependencies() {
            context.record_dependency(AssetDependencyEdge::new(
                dependency,
                None,
                AssetDependencyKind::Weak,
            ));
        }
        Ok(table)
    }
}

/// Emitted after the registry accepts a replacement and commits all registered typed views.
#[derive(Clone, Debug, PartialEq, Eq, Message)]
pub struct DataTableReloaded {
    pub handle: Handle<DataTableAsset>,
    pub table_id: String,
    pub revision: AssetSlotRevision,
}

/// Discovers resident tables by their ID and retains the last accepted revision of each handle.
/// The first resident handle for an ID stays selected until removal. If multiple handles first
/// become resident together, the lowest ID wins. Table IDs are stable within a slot generation.
#[derive(Default, Resource)]
pub struct DataTableRegistry {
    tables: BTreeMap<String, Registration>,
}

type ErasedTable = Box<dyn Any + Send + Sync>;
type DecodeTable = fn(&DataTableAsset) -> Result<ErasedTable, DataTableError>;

struct TypedView {
    decode: DecodeTable,
    value: ErasedTable,
}

struct Registration {
    handle: Handle<DataTableAsset>,
    table: DataTableAsset,
    revision: AssetSlotRevision,
    observed: AssetSlotRevision,
    views: BTreeMap<TypeId, TypedView>,
    error: Option<DataTableError>,
}

impl DataTableRegistry {
    #[must_use]
    pub fn handle(&self, table_id: &str) -> Option<Handle<DataTableAsset>> {
        self.tables.get(table_id).map(|entry| entry.handle)
    }

    /// Returns the table revision consistent with the registry's typed views.
    #[must_use]
    pub fn table(&self, table_id: &str) -> Option<&DataTableAsset> {
        self.tables.get(table_id).map(|entry| &entry.table)
    }

    #[must_use]
    pub fn revision(&self, table_id: &str) -> Option<&AssetSlotRevision> {
        self.tables.get(table_id).map(|entry| &entry.revision)
    }

    /// The latest rejection by the registry. Byte decode failures are reported by `AssetStates`.
    #[must_use]
    pub fn last_reload_error(&self, table_id: &str) -> Option<&DataTableError> {
        self.tables.get(table_id)?.error.as_ref()
    }

    /// Validates and subscribes a typed view of a resident table to future reloads.
    pub fn register_typed<K, R>(&mut self, table_id: &str) -> Result<(), DataTableError>
    where
        K: TableKeyType + Send + Sync + 'static,
        R: TableRow + Send + Sync + 'static,
    {
        let entry = self
            .tables
            .get_mut(table_id)
            .ok_or_else(|| DataTableError::UnknownTable(table_id.to_owned()))?;
        if let std::collections::btree_map::Entry::Vacant(view) =
            entry.views.entry(TypeId::of::<TypedDataTable<K, R>>())
        {
            let decode: DecodeTable = |table| Ok(Box::new(TypedDataTable::<K, R>::decode(table)?));
            view.insert(TypedView {
                decode,
                value: decode(&entry.table)?,
            });
        }
        Ok(())
    }

    #[must_use]
    pub fn typed<K: 'static, R: 'static>(&self, table_id: &str) -> Option<&TypedDataTable<K, R>> {
        let entry = self.tables.get(table_id)?;
        entry
            .views
            .get(&TypeId::of::<TypedDataTable<K, R>>())?
            .value
            .downcast_ref()
    }

    fn sync(
        &mut self,
        assets: &Assets<DataTableAsset>,
        messages: &mut MessageWriter<DataTableReloaded>,
    ) {
        self.tables.retain(|table_id, entry| {
            let Some(candidate) = assets.get(entry.handle) else {
                return false;
            };
            let revision = assets.slot_revision(entry.handle);
            if !entry.observed.same_generation(&revision) {
                return false;
            }
            if revision != entry.observed {
                entry.observed = revision;
                match entry.accept(table_id, candidate) {
                    Ok(()) => {
                        entry.error = None;
                        messages.write(DataTableReloaded {
                            handle: entry.handle,
                            table_id: table_id.clone(),
                            revision: entry.revision.clone(),
                        });
                    }
                    Err(error) => entry.error = Some(error),
                }
            }
            true
        });

        let registered: BTreeSet<_> = self
            .tables
            .values()
            .map(|entry| entry.handle.id())
            .collect();
        let mut new = BTreeMap::<&str, (Handle<DataTableAsset>, &DataTableAsset)>::new();
        for (handle, table) in assets.iter() {
            let id = table.table_id();
            if registered.contains(&handle.id()) || self.tables.contains_key(id) {
                continue;
            }
            let candidate = new.entry(id).or_insert((handle, table));
            if handle.id() < candidate.0.id() {
                *candidate = (handle, table);
            }
        }
        for (id, (handle, table)) in new {
            let revision = assets.slot_revision(handle);
            self.tables.insert(
                id.to_owned(),
                Registration {
                    handle,
                    table: table.clone(),
                    observed: revision.clone(),
                    revision,
                    views: BTreeMap::new(),
                    error: None,
                },
            );
        }
    }
}

impl Registration {
    fn accept(&mut self, table_id: &str, candidate: &DataTableAsset) -> Result<(), DataTableError> {
        if candidate.table_id() != table_id {
            return Err(DataTableError::TableIdMismatch {
                expected: table_id.to_owned(),
                actual: candidate.table_id().to_owned(),
            });
        }
        let values = self
            .views
            .values()
            .map(|view| (view.decode)(candidate))
            .collect::<Result<Vec<_>, _>>()?;
        for (view, value) in self.views.values_mut().zip(values) {
            view.value = value;
        }
        self.table = candidate.clone();
        self.revision = self.observed.clone();
        Ok(())
    }
}

pub const DATA_TABLE_PLUGIN_ID: PluginId = PluginId::new("nara.data-table");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(DATA_TABLE_PLUGIN_ID, PluginCategory::Asset)
        .requires_plugins(&[ASSET_PLUGIN_ID]);

/// Installs table loading and post-publication registry synchronization.
#[derive(Clone, Copy, Debug, Default)]
pub struct DataTablePlugin;

impl Plugin for DataTablePlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_asset_loader(DataTableAssetLoader)?
            .init_resource::<DataTableRegistry>()?
            .add_message::<DataTableReloaded>()?
            .add_systems(
                CoreStage::TaskUpdate,
                sync_tables.after(AssetLoadSet::Publish),
            )?;
        Ok(())
    }
}

fn sync_tables(
    assets: Res<Assets<DataTableAsset>>,
    events: Res<AssetEvents>,
    mut registry: ResMut<DataTableRegistry>,
    mut messages: MessageWriter<DataTableReloaded>,
) {
    if assets.is_changed() || events.is_changed() {
        registry.sync(&assets, &mut messages);
    }
}
