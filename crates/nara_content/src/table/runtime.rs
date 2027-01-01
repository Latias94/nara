use std::{
    any::{Any, TypeId},
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    ASSET_PLUGIN_ID, AssetAppExt, AssetEvents, AssetHandleId, AssetLoadContext, AssetLoadSet,
    AssetLoader, AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle, NpakEntryKind,
    RuntimeAssetMode,
};
use nara_ecs::{DetectChanges, IntoScheduleConfigs, Message, MessageWriter, Res, ResMut, Resource};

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
        for edge in table.asset_dependency_edges() {
            context.record_dependency(edge);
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
///
/// Use [`Self::register_typed`] with a table ID and an optional handle from the asset server.
/// It accepts registrations before publication. [`Self::typed`] becomes available after
/// `DataTablePlugin` accepts the first revision and follows subsequent accepted revisions.
///
/// Discovery selects the highest priority handle, then stable [`AssetProductRef`] order
/// (product-backed assets ahead of anonymous in-memory handles), falling back to handle ID only
/// for anonymous handles with equal priority — unless an explicit handle was registered.
/// A rejected candidate leaves the published table intact until its slot is removed or a
/// replacement is accepted. Table IDs are stable within a slot generation.
#[derive(Default, Resource)]
pub struct DataTableRegistry {
    tables: BTreeMap<String, Registration>,
    priorities: BTreeMap<Handle<DataTableAsset>, i32>,
    dirty: bool,
}

type ErasedTable = Box<dyn Any + Send + Sync>;
type DecodeTable = fn(&DataTableAsset) -> Result<ErasedTable, DataTableError>;

#[derive(Default)]
struct Registration {
    target: Option<Handle<DataTableAsset>>,
    observed: Option<(Handle<DataTableAsset>, AssetSlotRevision)>,
    decoders: BTreeMap<TypeId, DecodeTable>,
    resident: Option<ResidentTable>,
    error: Option<DataTableError>,
}

struct ResidentTable {
    handle: Handle<DataTableAsset>,
    table: DataTableAsset,
    revision: AssetSlotRevision,
    views: BTreeMap<TypeId, ErasedTable>,
}

impl DataTableRegistry {
    #[must_use]
    pub fn handle(&self, table_id: &str) -> Option<Handle<DataTableAsset>> {
        Some(self.tables.get(table_id)?.resident.as_ref()?.handle)
    }

    /// Returns the table revision consistent with the registry's typed views.
    #[must_use]
    pub fn table(&self, table_id: &str) -> Option<&DataTableAsset> {
        Some(&self.tables.get(table_id)?.resident.as_ref()?.table)
    }

    #[must_use]
    pub fn revision(&self, table_id: &str) -> Option<&AssetSlotRevision> {
        Some(&self.tables.get(table_id)?.resident.as_ref()?.revision)
    }

    /// The latest rejection by the registry, including a failed first publication.
    /// Byte decode failures are reported by `AssetStates`.
    #[must_use]
    pub fn last_reload_error(&self, table_id: &str) -> Option<&DataTableError> {
        self.tables.get(table_id)?.error.as_ref()
    }

    /// Subscribes a typed view, including before the first asset publication.
    /// Pass `None` to discover the table by its authored ID, or a handle to follow that slot.
    /// The asset must declare `table_id`. Each ID follows one slot shared by its typed views.
    /// An accepted table is decoded immediately. Otherwise [`Self::typed`] returns `None`
    /// until the registry accepts a revision that all subscribed views can decode.
    pub fn register_typed<K, R>(
        &mut self,
        table_id: &str,
        target: impl Into<Option<Handle<DataTableAsset>>>,
    ) -> Result<(), DataTableError>
    where
        K: TableKeyType + Send + Sync + 'static,
        R: TableRow + Send + Sync + 'static,
    {
        if table_id.is_empty() {
            return Err(DataTableError::EmptyTableId);
        }
        let target = target.into();
        if let Some(handle) = target
            && let Some((id, _)) = self.tables.iter().find(|(id, entry)| {
                id.as_str() != table_id
                    && (entry.selected_handle() == Some(handle)
                        || entry.resident_handle() == Some(handle))
            })
        {
            return Err(DataTableError::TableIdMismatch {
                expected: id.clone(),
                actual: table_id.to_owned(),
            });
        }
        let entry = self.tables.entry(table_id.to_owned()).or_default();
        if let Some(handle) = target {
            if entry.target.is_some_and(|current| current != handle) {
                return Err(DataTableError::TableHandleConflict(table_id.to_owned()));
            }
            if entry
                .selected_handle()
                .is_some_and(|current| current != handle)
            {
                entry.clear_observation();
                if entry.resident_handle() != Some(handle) {
                    entry.resident = None;
                }
            }
        }
        self.dirty |= entry.add_view::<K, R>()?;
        if target.is_some() && target != entry.target {
            entry.target = target;
            self.dirty = true;
        }
        Ok(())
    }

    #[must_use]
    pub fn typed<K: 'static, R: 'static>(&self, table_id: &str) -> Option<&TypedDataTable<K, R>> {
        self.tables
            .get(table_id)?
            .resident
            .as_ref()?
            .views
            .get(&TypeId::of::<TypedDataTable<K, R>>())?
            .downcast_ref()
    }

    /// Sets an explicit discovery priority for a data table handle (higher wins on conflict).
    pub fn set_priority(&mut self, handle: Handle<DataTableAsset>, priority: i32) {
        if priority == 0 {
            self.dirty |= self.priorities.remove(&handle).is_some();
        } else {
            self.dirty |= self.priorities.insert(handle, priority) != Some(priority);
        }
    }

    fn sync(
        &mut self,
        assets: &Assets<DataTableAsset>,
        server: Option<&AssetServer>,
        messages: &mut MessageWriter<DataTableReloaded>,
    ) {
        self.dirty = false;
        self.priorities.retain(|&handle, _| {
            let id = handle.id();
            let revision = assets.slot_revision(handle);
            // A standalone handle has no server claim. Its first publication may still
            // be pending, but a vacant modified slot has already been removed.
            revision.is_resident()
                || server.is_some_and(|s| s.get_handle::<DataTableAsset>(id).is_some())
                || (id.is_anonymous() && !id.is_server_anonymous() && !revision.was_modified())
        });
        let mut pinned_handles = BTreeSet::new();
        for (table_id, entry) in &mut self.tables {
            // The last accepted slot may differ from the last attempted candidate.
            if let Some(resident) = &entry.resident {
                if !resident
                    .revision
                    .same_generation(&assets.slot_revision(resident.handle))
                {
                    entry.resident = None;
                } else if assets
                    .get(resident.handle)
                    .is_some_and(|table| table.table_id() != table_id)
                {
                    pinned_handles.insert(resident.handle.id());
                }
            }
            let Some(handle) = entry.selected_handle() else {
                continue;
            };
            let revision = assets.slot_revision(handle);
            if let Some(candidate) = assets.get(handle)
                && (entry.target.is_some() || entry.is_generation(handle, &revision))
            {
                // Rank implicit candidates before decoding so only one can publish per sync.
                if entry.target.is_some() || candidate.table_id() != table_id {
                    pinned_handles.insert(handle.id());
                    entry.observe(table_id, handle, candidate, revision, messages);
                }
            } else {
                entry.clear_observation();
            }
        }

        let rank = |handle: Handle<DataTableAsset>| {
            let priority = self.priorities.get(&handle).copied().unwrap_or(0);
            let product = server.and_then(|server| server.product(handle.id()));
            (Reverse(priority), product.is_none(), product, handle.id())
        };
        let mut best_implicit = BTreeMap::<
            &str,
            (
                (Reverse<i32>, bool, Option<AssetProductRef>, AssetHandleId),
                Handle<DataTableAsset>,
                &DataTableAsset,
            ),
        >::new();
        for (handle, table) in assets.iter() {
            let id = table.table_id();
            if pinned_handles.contains(&handle.id())
                || self
                    .tables
                    .get(id)
                    .is_some_and(|entry| entry.target.is_some())
            {
                continue;
            }
            let key = rank(handle);
            let candidate = best_implicit.entry(id).or_insert((key, handle, table));
            if key < candidate.0 {
                *candidate = (key, handle, table);
            }
        }
        for (id, (best_rank, handle, table)) in best_implicit {
            let entry = match self.tables.get_mut(id) {
                Some(entry) => entry,
                None => self.tables.entry(id.to_owned()).or_default(),
            };
            if entry
                .selected_handle()
                .is_none_or(|current| current == handle || best_rank < rank(current))
            {
                entry.observe(id, handle, table, assets.slot_revision(handle), messages);
            }
        }
        self.tables
            .retain(|_, entry| entry.selected_handle().is_some() || !entry.decoders.is_empty());
    }
}

impl Registration {
    fn add_view<K, R>(&mut self) -> Result<bool, DataTableError>
    where
        K: TableKeyType + Send + Sync + 'static,
        R: TableRow + Send + Sync + 'static,
    {
        let id = TypeId::of::<TypedDataTable<K, R>>();
        let Entry::Vacant(entry) = self.decoders.entry(id) else {
            return Ok(false);
        };
        let decode: DecodeTable = |table| Ok(Box::new(TypedDataTable::<K, R>::decode(table)?));
        if let Some(resident) = &mut self.resident {
            resident.views.insert(id, decode(&resident.table)?);
        }
        entry.insert(decode);
        Ok(true)
    }

    fn resident_handle(&self) -> Option<Handle<DataTableAsset>> {
        self.resident.as_ref().map(|resident| resident.handle)
    }

    fn selected_handle(&self) -> Option<Handle<DataTableAsset>> {
        self.target
            .or_else(|| self.observed.as_ref().map(|(handle, _)| *handle))
            .or_else(|| self.resident_handle())
    }

    fn is_generation(&self, handle: Handle<DataTableAsset>, revision: &AssetSlotRevision) -> bool {
        self.observed.as_ref().is_some_and(|(previous, observed)| {
            *previous == handle && observed.same_generation(revision)
        })
    }

    fn clear_observation(&mut self) {
        self.observed = None;
        self.error = None;
    }

    fn observe(
        &mut self,
        table_id: &str,
        handle: Handle<DataTableAsset>,
        candidate: &DataTableAsset,
        revision: AssetSlotRevision,
        messages: &mut MessageWriter<DataTableReloaded>,
    ) {
        if self
            .observed
            .as_ref()
            .is_some_and(|(previous, observed)| *previous == handle && *observed == revision)
        {
            return;
        }
        self.observed = Some((handle, revision));
        if self
            .resident
            .as_ref()
            .is_some_and(|resident| resident.handle == handle && resident.revision == revision)
        {
            self.error = None;
            return;
        }
        match self.decode_views(table_id, candidate) {
            Ok(views) => {
                self.error = None;
                let previous = self.resident.replace(ResidentTable {
                    handle,
                    table: candidate.clone(),
                    revision,
                    views,
                });
                if previous.is_some() {
                    messages.write(DataTableReloaded {
                        handle,
                        table_id: table_id.to_owned(),
                        revision,
                    });
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn decode_views(
        &self,
        table_id: &str,
        candidate: &DataTableAsset,
    ) -> Result<BTreeMap<TypeId, ErasedTable>, DataTableError> {
        if candidate.table_id() != table_id {
            return Err(DataTableError::TableIdMismatch {
                expected: table_id.to_owned(),
                actual: candidate.table_id().to_owned(),
            });
        }
        self.decoders
            .iter()
            .map(|(&id, decode)| Ok((id, decode(candidate)?)))
            .collect()
    }
}

pub const DATA_TABLE_PLUGIN_ID: PluginId = PluginId::new("nara.data-table");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(DATA_TABLE_PLUGIN_ID, PluginCategory::Asset)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Deterministic)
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
                sync_tables.in_set(AssetLoadSet::Refresh),
            )?;
        Ok(())
    }
}

fn sync_tables(
    assets: Res<Assets<DataTableAsset>>,
    server: Option<Res<AssetServer>>,
    events: Res<AssetEvents>,
    mut cursor: nara_ecs::Local<u64>,
    mut registry: ResMut<DataTableRegistry>,
    mut messages: MessageWriter<DataTableReloaded>,
) {
    let relevant = events.any_since(&mut cursor, |id| {
        assets.contains_id(id)
            || server
                .as_deref()
                .is_some_and(|server| server.get_handle::<DataTableAsset>(id).is_some())
    });
    if registry.dirty || assets.is_changed() || relevant {
        registry.sync(&assets, server.as_deref(), &mut messages);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_asset::{AssetPlugin, allocate_anonymous_handle};
    use nara_ecs::{MessageCursor, Messages};
    use nara_reflect::ComponentValue;

    use super::*;
    use crate::table::{TableColumnSchema, TableFieldType, TableRowRef, schema::TableSchema, wire};

    struct Cost(i32);

    impl TableRow for Cost {
        fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError> {
            Ok(Self(row.decode("cost")?))
        }
    }

    struct WideCost(i64);

    impl TableRow for WideCost {
        fn from_row(row: TableRowRef<'_>) -> Result<Self, DataTableError> {
            Ok(Self(row.decode("cost")?))
        }
    }

    fn table(id: &str, cost: i64) -> DataTableAsset {
        let column = |name: &str, kind| TableColumnSchema {
            name: name.to_owned(),
            kind,
            required: true,
            indexed: false,
            default: None,
        };
        let schema = TableSchema::new(
            id.to_owned(),
            "id",
            vec![
                column("id", TableFieldType::U64),
                column("cost", TableFieldType::I64),
            ],
        )
        .unwrap();
        let hash = wire::hash_schema(&schema).unwrap();
        let rows = vec![vec![ComponentValue::U64(1), ComponentValue::I64(cost)].into_boxed_slice()];
        DataTableAsset::from_sorted(schema, rows, hash).unwrap()
    }

    fn publish(app: &mut App, handle: Handle<DataTableAsset>, table: DataTableAsset) {
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<DataTableAsset>>()
            .insert(handle, table);
        app.update_with_delta(Duration::ZERO).unwrap();
    }

    #[test]
    fn retiring_an_unpublished_server_handle_removes_its_priority() {
        use nara_asset::AssetStore;
        use nara_ecs::bevy_ecs::system::SystemState;
        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_anonymous::<DataTableAsset>()
            .unwrap();
        world
            .resource_mut::<DataTableRegistry>()
            .set_priority(handle, 7);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<DataTableRegistry>()
                .priorities
                .get(&handle),
            Some(&7)
        );
        let world = app.world_mut().unwrap();
        let mut system = SystemState::<AssetStore<DataTableAsset>>::new(world);
        system.get_mut(world).unwrap().retire(handle).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            app.world()
                .resource::<DataTableRegistry>()
                .priorities
                .is_empty()
        );
    }

    #[test]
    fn discovery_priority_survives_preload_and_expires_on_removal() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        let fallback = allocate_anonymous_handle().unwrap();
        publish(&mut app, fallback, table("inventory", 1));
        for n in 2..34 {
            let handle = allocate_anonymous_handle().unwrap();
            app.world_mut()
                .unwrap()
                .resource_mut::<DataTableRegistry>()
                .set_priority(handle, 1);
            app.update_with_delta(Duration::ZERO).unwrap();
            publish(&mut app, handle, table("inventory", n));
            assert_eq!(
                app.world()
                    .resource::<DataTableRegistry>()
                    .handle("inventory"),
                Some(handle)
            );
            app.world_mut()
                .unwrap()
                .resource_mut::<Assets<DataTableAsset>>()
                .remove(handle)
                .unwrap();
            app.update_with_delta(Duration::ZERO).unwrap();
            let registry = app.world().resource::<DataTableRegistry>();
            assert_eq!(registry.handle("inventory"), Some(fallback));
            assert!(registry.priorities.is_empty());
        }
    }

    #[test]
    fn pending_name_subscriptions_hydrate_together_and_keep_last_good_values() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
        registry
            .register_typed::<u32, Cost>("inventory", None)
            .unwrap();
        registry
            .register_typed::<u32, WideCost>("inventory", None)
            .unwrap();
        assert!(registry.typed::<u32, Cost>("inventory").is_none());
        app.update_with_delta(Duration::ZERO).unwrap();

        let handle = allocate_anonymous_handle().unwrap();
        let too_large = i64::from(i32::MAX) + 1;
        publish(&mut app, handle, table("inventory", too_large));
        let registry = app.world().resource::<DataTableRegistry>();
        assert!(registry.table("inventory").is_none());
        assert!(registry.typed::<u32, WideCost>("inventory").is_none());
        assert!(matches!(
            registry.last_reload_error("inventory"),
            Some(DataTableError::TypedRow { .. })
        ));

        publish(&mut app, handle, table("inventory", 4));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.handle("inventory"), Some(handle));
        assert!(registry.last_reload_error("inventory").is_none());
        let accepted = *registry.revision("inventory").unwrap();

        publish(&mut app, handle, table("inventory", too_large));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.revision("inventory"), Some(&accepted));
        assert_eq!(
            registry
                .typed::<u32, Cost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            4
        );
        assert_eq!(
            registry
                .typed::<u32, WideCost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            4
        );
        let mut cursor = MessageCursor::<DataTableReloaded>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<DataTableReloaded>>())
                .count(),
            0
        );

        publish(&mut app, handle, table("inventory", 9));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_ne!(registry.revision("inventory"), Some(&accepted));
        assert_eq!(
            registry
                .typed::<u32, Cost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            9
        );
        assert_eq!(
            registry
                .typed::<u32, WideCost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            9
        );
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<DataTableReloaded>>())
                .count(),
            1
        );
    }

    #[test]
    fn rejected_priority_switch_keeps_views_until_the_published_slot_is_removed() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        let low = allocate_anonymous_handle().unwrap();
        let high = allocate_anonymous_handle().unwrap();
        let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
        registry
            .register_typed::<u32, Cost>("inventory", None)
            .unwrap();
        registry
            .register_typed::<u32, WideCost>("inventory", None)
            .unwrap();
        registry.set_priority(high, 1);
        let good = table("inventory", 4);
        publish(&mut app, low, good.clone());
        let accepted = *app
            .world()
            .resource::<DataTableRegistry>()
            .revision("inventory")
            .unwrap();
        publish(&mut app, high, table("inventory", i64::MAX));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.handle("inventory"), Some(low));
        assert_eq!(registry.revision("inventory"), Some(&accepted));
        assert_eq!(registry.table("inventory"), Some(&good));
        assert_eq!(
            registry
                .typed::<u32, Cost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            4
        );
        assert_eq!(
            registry
                .typed::<u32, WideCost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            4
        );
        assert!(matches!(
            registry.last_reload_error("inventory"),
            Some(DataTableError::TypedRow { .. })
        ));
        let mut cursor = MessageCursor::<DataTableReloaded>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<DataTableReloaded>>())
                .count(),
            0
        );

        let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
        assert!(matches!(
            registry.register_typed::<u32, Cost>("other", low),
            Err(DataTableError::TableIdMismatch { .. })
        ));
        registry.set_priority(high, -1);
        app.update_with_delta(Duration::ZERO).unwrap();
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.revision("inventory"), Some(&accepted));
        assert!(registry.last_reload_error("inventory").is_none());
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<DataTableReloaded>>())
                .count(),
            0
        );

        app.world_mut()
            .unwrap()
            .resource_mut::<DataTableRegistry>()
            .set_priority(high, 1);
        app.update_with_delta(Duration::ZERO).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<DataTableAsset>>()
            .remove(low)
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let registry = app.world().resource::<DataTableRegistry>();
        assert!(registry.table("inventory").is_none());
        assert!(registry.typed::<u32, Cost>("inventory").is_none());
        assert!(registry.last_reload_error("inventory").is_some());
    }

    #[test]
    fn valid_priority_switch_publishes_one_reload_with_the_new_views() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        let low = allocate_anonymous_handle().unwrap();
        let high = allocate_anonymous_handle().unwrap();
        let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
        registry
            .register_typed::<u32, Cost>("inventory", None)
            .unwrap();
        registry.set_priority(high, 1);
        publish(&mut app, low, table("inventory", 4));
        publish(&mut app, high, table("inventory", 9));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.handle("inventory"), Some(high));
        assert_eq!(
            registry
                .typed::<u32, Cost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            9
        );
        let mut cursor = MessageCursor::<DataTableReloaded>::default();
        let mut events = cursor.read(app.world().resource::<Messages<DataTableReloaded>>());
        let event = events.next().unwrap();
        assert_eq!(event.table_id, "inventory");
        assert_eq!(event.handle, high);
        assert_eq!(Some(&event.revision), registry.revision("inventory"));
        assert!(events.next().is_none());
    }

    #[test]
    fn pending_explicit_handle_reserves_the_id_and_survives_eviction() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        let other = allocate_anonymous_handle().unwrap();
        let selected = allocate_anonymous_handle().unwrap();
        let mut registry = app.world_mut().unwrap().resource_mut::<DataTableRegistry>();
        registry
            .register_typed::<u32, Cost>("inventory", selected)
            .unwrap();
        assert!(matches!(
            registry.register_typed::<u32, Cost>("inventory", other),
            Err(DataTableError::TableHandleConflict(_))
        ));
        assert!(matches!(
            registry.register_typed::<u32, Cost>("equipment", selected),
            Err(DataTableError::TableIdMismatch { .. })
        ));

        publish(&mut app, other, table("inventory", 4));
        assert!(
            app.world()
                .resource::<DataTableRegistry>()
                .table("inventory")
                .is_none()
        );
        publish(&mut app, selected, table("different", 7));
        let registry = app.world().resource::<DataTableRegistry>();
        assert!(matches!(
            registry.last_reload_error("inventory"),
            Some(DataTableError::TableIdMismatch { .. })
        ));

        publish(&mut app, selected, table("inventory", 9));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.handle("inventory"), Some(selected));
        assert_eq!(
            registry
                .typed::<u32, Cost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            9
        );

        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<DataTableAsset>>()
            .remove(selected)
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(
            app.world()
                .resource::<DataTableRegistry>()
                .typed::<u32, Cost>("inventory")
                .is_none()
        );
        publish(&mut app, selected, table("inventory", 12));
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(
            registry
                .typed::<u32, Cost>("inventory")
                .unwrap()
                .get(&1)
                .unwrap()
                .0,
            12
        );
    }

    #[cfg(feature = "cooked")]
    #[test]
    fn implicit_table_conflicts_prefer_priority_then_product_ref_deterministically() {
        use nara_asset::{
            AssetAppExt, AssetServer, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
            load_asset_sync,
            source::{MemoryAssetSource, asset_id_path},
        };
        use nara_core::AssetId;

        let id_low: AssetId = "10000000-0000-0000-0000-000000000001".parse().unwrap();
        let id_high: AssetId = "10000000-0000-0000-0000-000000000002".parse().unwrap();
        let mut files = MemoryAssetSource::new();
        files
            .insert(
                &asset_id_path(id_low),
                table("inventory", 10).encode_cooked().unwrap(),
            )
            .unwrap();
        files
            .insert(
                &asset_id_path(id_high),
                table("inventory", 20).encode_cooked().unwrap(),
            )
            .unwrap();

        let mut app = App::new();
        app.add_plugins((AssetPlugin, DataTablePlugin)).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [
                (id_low, NpakEntryKind::DataTable),
                (id_high, NpakEntryKind::DataTable),
            ],
        ))
        .unwrap();

        // Allocate an anonymous handle first (lower handle id) and load higher AssetId before lower AssetId.
        let anon = allocate_anonymous_handle().unwrap();
        publish(&mut app, anon, table("inventory", 99));
        let handle_high =
            load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), id_high).unwrap();
        let handle_low =
            load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), id_low).unwrap();
        assert!(
            app.world()
                .resource::<AssetServer>()
                .product(handle_low.id())
                .is_some()
        );
        app.update_with_delta(Duration::ZERO).unwrap();

        // At equal priority (0), stable AssetProductRef order beats anonymous handles and load order.
        let registry = app.world().resource::<DataTableRegistry>();
        assert_eq!(registry.handle("inventory"), Some(handle_low));
        assert_eq!(registry.table("inventory").unwrap().len(), 1);

        // Explicit priority overrides product ref order.
        app.world_mut()
            .unwrap()
            .resource_mut::<DataTableRegistry>()
            .set_priority(handle_high, 5);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<DataTableRegistry>()
                .handle("inventory"),
            Some(handle_high)
        );
    }
}
