//! Typed, game-owned checkpoint slots for desktop and the browser.
//!
//! Register named slots with [`SaveAppExt::register_save_slot`]. Each save schema gets its own
//! [`SaveManager<T>`] resource. Storage is polled during `CoreStage::TaskUpdate`, including
//! during [`nara_app::App::step_fixed`] and while gameplay is paused. Look up a registered
//! [`ManagedSaveSlot<T>`] via [`SaveManager::get`] / [`SaveManager::get_mut`], then read its
//! latest verified `snapshot()` and submit a complete snapshot with `checkpoint(value)`. Use
//! `status()` for startup and `last_receipt()` for confirmation.
//! Desktop writes can complete during the call. Browser writes complete after polling.
//!
//! ```
//! # use nara_reflect::Schema;
//! use nara_ecs::EcsResult;
//! use nara_app::App;
//! use nara_save::prelude::*;
//!
//! fn install<T: Schema>(app: &mut App, config: SaveManagerConfig<T>) -> EcsResult {
//!     app.register_save_slot(config)?;
//!     Ok(())
//! }
//! ```

use std::{
    any::TypeId,
    collections::{BTreeMap, btree_map::Entry},
    marker::PhantomData,
    sync::Arc,
    time::Duration,
};

use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RealTime,
};
use nara_core::DocumentId;
use nara_ecs::{Res, ResMut, Resource};
use nara_reflect::Schema;

use crate::{
    LoadedSaveSlot, SaveCommitRequest, SaveError, SaveLimits, SaveLocation, SaveOperationId,
    SaveSlotKey, SaveStore, normalize_app_id, wire::SaveSchema,
};

mod close;
pub use close::SaveCloseOutcome;
#[cfg(any(unix, windows))]
mod desktop;
mod lifecycle;
mod session;
pub use crate::SavePersistence;
pub use lifecycle::{SaveFailure, SaveLifecycleEvent, SaveReadiness};
#[cfg(not(any(unix, windows)))]
mod web;
#[cfg(any(unix, windows))]
use crate::FileSaveBackend as PlatformBackend;
#[cfg(any(unix, windows))]
pub trait ManagedBackend: crate::SaveBackend + Send + Sync + 'static {}
#[cfg(any(unix, windows))]
impl<B: crate::SaveBackend + Send + Sync + 'static> ManagedBackend for B {}
#[cfg(not(any(
    unix,
    windows,
    all(feature = "web-save", target_arch = "wasm32", target_os = "unknown")
)))]
use crate::MemorySaveBackend as PlatformBackend;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
use crate::ResilientWebSaveBackend as PlatformBackend;
#[cfg(not(any(unix, windows)))]
pub use web::ManagedBackend;

#[cfg(any(unix, windows))]
pub use desktop::DesktopSaveSlot;
#[cfg(any(unix, windows))]
pub use desktop::DesktopSaveSlot as ManagedSaveSlot;
#[cfg(not(any(unix, windows)))]
pub use web::WebSaveSlot as ManagedSaveSlot;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
pub use web::{WebSaveSlot, notify_web_save_status};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedImportPolicy {
    RequireUnchanged,
}

#[derive(Debug)]
pub struct ManagedImportRequest {
    pub expected_revision: Option<crate::SaveRevision>,
    pub operation_id: SaveOperationId,
    pub bytes: Vec<u8>,
    pub policy: ManagedImportPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedImportStatus {
    Import,
    Indeterminate,
    Committed(crate::SaveCommitReceipt),
    Conflict(Option<crate::SaveRevision>),
    Rejected(String),
}
impl ManagedImportStatus {
    fn active(&self) -> bool {
        matches!(self, Self::Import | Self::Indeterminate)
    }
}

impl<T: Schema, B: ManagedBackend> ManagedSaveSlot<T, B> {
    /// The last verified observation, including an empty storage incarnation if known.
    pub fn observed_revision(&self) -> Option<crate::SaveRevision> {
        self.view.revision
    }

    /// Status is retained until the next import is admitted.
    pub fn import_status(&self, id: SaveOperationId) -> Option<&ManagedImportStatus> {
        self.view
            .import
            .as_ref()
            .filter(|(key, _)| *key == id)
            .map(|(_, status)| status)
    }

    /// Explicitly retry an indeterminate verified import. Only the original operation
    /// and bytes may be resubmitted after an unchanged-baseline observation.
    pub fn retry_indeterminate_import(&mut self, id: SaveOperationId) -> Result<(), SaveError> {
        if self.closing {
            return Err(SaveError::Closing);
        }
        self.idle
            .as_mut()
            .ok_or(SaveError::SlotBusy)?
            .retry_import(id)?;
        self.start_import();
        Ok(())
    }

    /// Admit one exclusive operation. Typed validation and strict CAS run on the worker.
    pub fn try_import_verified(&mut self, request: ManagedImportRequest) -> Result<(), SaveError> {
        #[cfg(any(unix, windows))]
        self.check_coordinates()?;
        if self.closing {
            return Err(SaveError::Closing);
        }
        if self.has_active_task() || self.has_pending_write() {
            return Err(SaveError::SlotBusy);
        }
        let id = request.operation_id;
        self.idle
            .as_mut()
            .ok_or(SaveError::SlotBusy)?
            .begin_import(request)?;
        self.view.import = Some((id, ManagedImportStatus::Import));
        self.start_import();
        Ok(())
    }
}

/// Reconciles a queued local checkpoint with the latest verified remote snapshot.
/// The remote snapshot may already include the local checkpoint when a receipt was evicted.
pub trait SaveMerge<T>: Send + Sync + 'static {
    fn merge(&self, local: &T, remote: &T) -> T;
}

impl<T, F: Fn(&T, &T) -> T + Send + Sync + 'static> SaveMerge<T> for F {
    fn merge(&self, local: &T, remote: &T) -> T {
        self(local, remote)
    }
}

/// Writes the latest local checkpoint after observing the current storage revision.
#[derive(Clone, Copy, Debug, Default)]
pub struct LastWriteWins;

impl<T: Clone> SaveMerge<T> for LastWriteWins {
    fn merge(&self, local: &T, _remote: &T) -> T {
        local.clone()
    }
}

type PrepareMigration = dyn Fn(
        LoadedSaveSlot,
        SaveSlotKey,
        SaveOperationId,
        SaveSchema,
    ) -> Result<Option<SaveCommitRequest>, SaveError>
    + Send
    + Sync;

#[derive(Clone)]
enum MigrationPolicy {
    Typed(Arc<PrepareMigration>),
    Chain(Arc<crate::SaveMigrationChain>),
}

pub struct SaveManagerConfig<T> {
    namespace: Arc<str>,
    role: Arc<str>,
    pub slot: SaveSlotKey,
    pub limits: crate::SaveLimits,
    /// How long Web startup may block on the initial snapshot. `None` waits for the load.
    pub startup_timeout: Option<Duration>,
    merge: Option<Arc<dyn SaveMerge<T>>>,
    migration: Option<MigrationPolicy>,
}

impl<T> Clone for SaveManagerConfig<T> {
    fn clone(&self) -> Self {
        Self {
            namespace: self.namespace.clone(),
            role: self.role.clone(),
            slot: self.slot.clone(),
            limits: self.limits,
            startup_timeout: self.startup_timeout,
            merge: self.merge.clone(),
            migration: self.migration.clone(),
        }
    }
}

impl<T> SaveManagerConfig<T> {
    /// Selects the namespace of an existing project by its durable ID.
    pub fn new(project_id: DocumentId, slot: SaveSlotKey) -> Self {
        Self::with_namespace(project_id.to_string().into(), slot)
    }

    /// Uses a portable application name such as `my-game` for the desktop directory and
    /// browser database. Application names are ASCII and case-insensitive.
    pub fn for_app(app: &str, slot: &str) -> Result<Self, SaveError> {
        Ok(Self::with_namespace(
            normalize_app_id(app)?.into(),
            SaveSlotKey::new(slot)?,
        ))
    }

    fn with_namespace(namespace: Arc<str>, slot: SaveSlotKey) -> Self {
        Self {
            namespace,
            role: Arc::from("game"),
            slot,
            limits: crate::SaveLimits::default(),
            startup_timeout: Some(Duration::from_secs(5)),
            merge: None,
            migration: None,
        }
    }
}

impl<T: Schema> SaveManagerConfig<T> {
    /// Upgrade an older game payload in one CAS commit. The chain runs on the
    /// session worker and the verified source is retained as migration evidence.
    #[must_use]
    pub fn with_migration_chain(mut self, chain: crate::SaveMigrationChain) -> Self {
        self.migration = Some(MigrationPolicy::Chain(Arc::new(chain)));
        self
    }

    /// Converts a verified older schema and commits it with the original snapshot as backup.
    /// As in [`crate::SaveStore::commit_migration_async`], `Old` must match the stored version,
    /// wire hash, and typed codec. The hook should be deterministic and free of side effects.
    #[must_use]
    pub fn with_migration<Old: Schema>(
        mut self,
        migrate: impl Fn(Old) -> Result<T, SaveError> + Send + Sync + 'static,
    ) -> Self {
        self.migration = Some(MigrationPolicy::Typed(Arc::new(
            move |loaded, slot, operation, schema| {
                loaded.migration_request_with_schema(slot, operation, &migrate, schema)
            },
        )));
        self
    }
}

#[derive(Default)]
enum Binding {
    #[default]
    Unbound,
    Namespace(Arc<str>),
    // No durable coordinates exist for comparing unrelated stores.
    Explicit,
}

impl Binding {
    fn bind(&mut self, namespace: &str) {
        if matches!(self, Self::Unbound) {
            *self = if namespace.is_empty() {
                Self::Explicit
            } else {
                Self::Namespace(namespace.into())
            };
        }
    }
}

/// Multiple named checkpoint slots sharing one save schema and project identity.
/// A manager opened on an anonymous explicit store owns just that binding.
/// Its storage identity reports an empty namespace and role.
#[derive(Resource)]
pub struct SaveManager<T, B = PlatformBackend> {
    closing: bool,
    binding: Binding,
    slots: BTreeMap<String, ManagedSaveSlot<T, B>>,
}

impl<T, B> Default for SaveManager<T, B> {
    fn default() -> Self {
        Self {
            closing: false,
            binding: Binding::Unbound,
            slots: BTreeMap::new(),
        }
    }
}

impl<T: Schema> SaveManager<T> {
    /// Opens the verified "default" slot. Await the initial transaction on Web.
    #[cfg(any(unix, windows))]
    pub fn open_with_store<B: ManagedBackend>(
        store: SaveStore<B>,
        limits: SaveLimits,
    ) -> Result<SaveManager<T, B>, SaveError> {
        Self::open_named_with_store(store, "default", limits)
    }

    /// Opens a named slot and returns initial storage or decoding errors directly.
    #[cfg(any(unix, windows))]
    pub fn open_named_with_store<B: ManagedBackend>(
        store: SaveStore<B>,
        slot_key: impl Into<String>,
        limits: SaveLimits,
    ) -> Result<SaveManager<T, B>, SaveError> {
        let config =
            Self::explicit_config(slot_key, limits, store.backend().storage_coordinates())?;
        store.backend().verify_access()?;
        SaveManager::from_slot(DesktopSaveSlot::try_with_store_blocking(config, store)?)
    }

    /// Opens the verified "default" slot. Await the initial transaction on Web.
    #[cfg(not(any(unix, windows)))]
    pub async fn open_with_store<B: ManagedBackend>(
        store: SaveStore<B>,
        limits: SaveLimits,
    ) -> Result<SaveManager<T, B>, SaveError> {
        Self::open_named_with_store(store, "default", limits).await
    }

    /// Opens a named slot and returns initial storage or decoding errors directly.
    #[cfg(not(any(unix, windows)))]
    pub async fn open_named_with_store<B: ManagedBackend>(
        store: SaveStore<B>,
        slot_key: impl Into<String>,
        limits: SaveLimits,
    ) -> Result<SaveManager<T, B>, SaveError> {
        let config =
            Self::explicit_config(slot_key, limits, store.backend().storage_coordinates())?;
        SaveManager::from_slot(ManagedSaveSlot::verified(config, store).await?)
    }

    fn explicit_config(
        slot_key: impl Into<String>,
        limits: SaveLimits,
        coordinates: Option<(&str, &str)>,
    ) -> Result<SaveManagerConfig<T>, SaveError> {
        let limits = SaveLimits::new(limits.max_payload_bytes, limits.max_collection_elements)?;
        let key = SaveSlotKey::new(&slot_key.into())?;
        // Empty coordinates denote an anonymous store. Its manager is sealed to
        // the supplied slot because equality of two anonymous stores is unknowable.
        let (namespace, role) = coordinates.unwrap_or_default();
        Ok(SaveManagerConfig::with_namespace(Arc::from(namespace), key)
            .with_role(role)
            .with_limits(limits))
    }

    /// Creates the directory if needed and synchronously verifies the named slot.
    /// Subsequent writes use the normal asynchronous checkpoint queue.
    #[cfg(any(unix, windows))]
    pub fn open_in_dir(
        dir: impl Into<std::path::PathBuf>,
        slot_key: impl Into<String>,
        limits: SaveLimits,
    ) -> Result<Self, SaveError> {
        Self::open_named_with_store(SaveStore::in_dir(dir), slot_key, limits)
    }

    /// Opens a named desktop slot with the default save budgets.
    #[cfg(any(unix, windows))]
    pub fn open_in_dir_default(
        dir: impl Into<std::path::PathBuf>,
        slot_key: impl Into<String>,
    ) -> Result<Self, SaveError> {
        Self::open_in_dir(dir, slot_key, SaveLimits::default())
    }

    /// Opens a named slot or reuses it if the namespace and role match.
    /// Each manager is bound to the namespace of its first successful registration.
    pub fn open(
        &mut self,
        config: SaveManagerConfig<T>,
    ) -> Result<&mut ManagedSaveSlot<T>, SaveError> {
        self.open_with(config, ManagedSaveSlot::new)
    }

    /// Opens a browser slot or reuses it if the namespace and role match.
    #[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
    pub fn open_with_backend(
        &mut self,
        config: SaveManagerConfig<T>,
        backend: crate::ResilientWebSaveBackend,
    ) -> Result<&mut ManagedSaveSlot<T>, SaveError> {
        if let Some(role) = backend.role() {
            config.check_role(role)?;
        }
        self.open_with(config, |config| WebSaveSlot::with_backend(config, backend))
    }

    fn open_with(
        &mut self,
        config: SaveManagerConfig<T>,
        create: impl FnOnce(SaveManagerConfig<T>) -> Result<ManagedSaveSlot<T>, SaveError>,
    ) -> Result<&mut ManagedSaveSlot<T>, SaveError> {
        self.check_namespace(config.namespace())?;
        match self.slots.entry(config.slot.as_str().to_owned()) {
            Entry::Occupied(entry) => {
                config.check_role(entry.get().role())?;
                Ok(entry.into_mut())
            }
            Entry::Vacant(entry) => {
                let slot = create(config)?;
                self.binding.bind(slot.namespace());
                Ok(entry.insert(slot))
            }
        }
    }
}
impl<T: Schema, B: ManagedBackend> SaveManager<T, B> {
    fn from_slot(slot: ManagedSaveSlot<T, B>) -> Result<Self, SaveError> {
        let mut manager = Self::default();
        manager.try_insert(slot)?;
        Ok(manager)
    }

    /// Registers an explicitly constructed slot. An occupied name requires [`Self::replace`].
    pub fn try_insert(&mut self, slot: ManagedSaveSlot<T, B>) -> Result<(), SaveError> {
        #[cfg(any(unix, windows))]
        slot.check_coordinates()?;
        self.check_namespace(slot.namespace())?;
        match self.slots.entry(slot.key().as_str().to_owned()) {
            Entry::Occupied(entry) => Err(SaveError::SlotAlreadyRegistered(entry.key().clone())),
            Entry::Vacant(entry) => {
                self.binding.bind(slot.namespace());
                entry.insert(slot);
                Ok(())
            }
        }
    }

    /// Installs a slot in the same namespace and returns the displaced slot with its pending I/O.
    /// The caller can keep polling the returned slot to settle any outstanding checkpoint.
    pub fn replace(
        &mut self,
        slot: ManagedSaveSlot<T, B>,
    ) -> Result<Option<ReplacedSaveSlot<T, B>>, SaveError> {
        #[cfg(any(unix, windows))]
        slot.check_coordinates()?;
        self.check_namespace(slot.namespace())?;
        self.binding.bind(slot.namespace());
        Ok(self
            .slots
            .insert(slot.key().as_str().to_owned(), slot)
            .map(ReplacedSaveSlot::from_slot))
    }

    /// Unregister without deleting storage. Poll and drain the returned slot to
    /// finish pending work and observe its remaining events.
    pub fn remove(&mut self, name: &str) -> Option<ReplacedSaveSlot<T, B>> {
        if self.closing {
            return None;
        }
        self.slots.remove(name).map(ReplacedSaveSlot::from_slot)
    }

    fn check_namespace(&self, namespace: &str) -> Result<(), SaveError> {
        if self.closing {
            return Err(SaveError::Closing);
        }
        match &self.binding {
            Binding::Unbound => Ok(()),
            Binding::Namespace(bound) if bound.as_ref() == namespace => Ok(()),
            Binding::Namespace(bound) => Err(SaveError::WrongNamespace {
                expected: bound.to_string(),
                actual: namespace.to_owned(),
            }),
            Binding::Explicit => Err(SaveError::WrongNamespace {
                expected: String::new(),
                actual: namespace.to_owned(),
            }),
        }
    }

    pub fn get(&self, name: &str) -> Option<&ManagedSaveSlot<T, B>> {
        self.slots.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut ManagedSaveSlot<T, B>> {
        self.slots.get_mut(name)
    }

    /// Enqueues a checkpoint for a registered slot.
    pub fn checkpoint(&mut self, name: &str, value: T) -> Result<(), SaveError> {
        self.get_mut(name)
            .ok_or_else(|| SaveError::NotFound(SaveLocation::Slot(name.to_owned())))?
            .checkpoint(value)
    }

    #[must_use]
    pub fn snapshot(&self, name: &str) -> Option<&T> {
        self.get(name)?.snapshot()
    }

    /// Inspect storage for an idle registered slot, even after a failed opening
    /// read. This does not replace the session's snapshot or write baseline.
    pub async fn load_with_recovery(
        &self,
        name: &str,
    ) -> Result<crate::RecoveredSave<T>, SaveError> {
        let slot = self
            .get(name)
            .ok_or_else(|| SaveError::NotFound(SaveLocation::Slot(name.into())))?;
        #[cfg(any(unix, windows))]
        slot.check_coordinates()?;
        let session = slot.idle.as_ref().ok_or(SaveError::SlotBusy)?;
        match &session.migration {
            Some(MigrationPolicy::Chain(chain)) => {
                session
                    .store
                    .load_with_recovery_and_chain_async(slot.key(), chain)
                    .await
            }
            _ => session.store.load_with_recovery_async(slot.key()).await,
        }
    }

    #[must_use]
    pub fn status(&self, name: &str) -> Option<&SaveSlotStatus> {
        self.get(name).map(ManagedSaveSlot::status)
    }

    #[must_use]
    pub fn is_ready(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|slot| slot.status() == &SaveSlotStatus::Ready && !slot.is_busy())
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &ManagedSaveSlot<T, B>)> {
        self.slots.iter().map(|(name, slot)| (name.as_str(), slot))
    }

    pub fn slot_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.slots.keys().map(String::as_str)
    }

    /// Registered keys in canonical name order. Flat slots have no class.
    pub fn list_by_class(&self, class: crate::SaveSlotClass) -> impl Iterator<Item = &str> {
        self.slot_names().filter(move |key| {
            crate::SaveSlotClass::split(key).is_some_and(|(found, _)| found == class)
        })
    }

    pub fn poll(&mut self, real_delta: Duration) {
        for slot in self.slots.values_mut() {
            slot.poll(real_delta);
        }
    }
}

pub struct ReplacedSaveSlot<T, B = PlatformBackend> {
    pub slot: ManagedSaveSlot<T, B>,
    /// A write was queued or awaiting confirmation when this slot left the manager.
    pub had_pending_write: bool,
}

impl<T: Schema, B: ManagedBackend> ReplacedSaveSlot<T, B> {
    fn from_slot(slot: ManagedSaveSlot<T, B>) -> Self {
        Self {
            had_pending_write: slot.has_pending_write(),
            slot,
        }
    }
}

/// Registers and polls typed save slots from independent game modules.
pub trait SaveAppExt {
    /// Include a game-owned slot in the runtime close barrier. The game keeps polling
    /// during play. An absent resource or optional slot has no work to drain.
    fn register_save_slot_close<R, T: Schema, B: ManagedBackend>(
        &mut self,
        slot: fn(&mut R) -> Option<&mut ManagedSaveSlot<T, B>>,
    ) -> Result<&mut Self, PluginError>
    where
        R: Resource<Mutability = nara_ecs::bevy_ecs::component::Mutable>;

    /// Opens the slot once and shares one poll system per schema.
    fn register_save_slot<T: Schema>(
        &mut self,
        config: SaveManagerConfig<T>,
    ) -> Result<&mut Self, RegisterSaveSlotError>;
}

#[derive(Debug, thiserror::Error)]
pub enum RegisterSaveSlotError {
    #[error(transparent)]
    App(#[from] PluginError),
    #[error(transparent)]
    Save(#[from] SaveError),
}

impl SaveAppExt for App {
    fn register_save_slot_close<R, T: Schema, B: ManagedBackend>(
        &mut self,
        slot: fn(&mut R) -> Option<&mut ManagedSaveSlot<T, B>>,
    ) -> Result<&mut Self, PluginError>
    where
        R: Resource<Mutability = nara_ecs::bevy_ecs::component::Mutable>,
    {
        close::standalone(self, slot)?;
        Ok(self)
    }

    fn register_save_slot<T: Schema>(
        &mut self,
        config: SaveManagerConfig<T>,
    ) -> Result<&mut Self, RegisterSaveSlotError> {
        install_slots::<T>(self)?;
        #[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
        {
            let installed = self
                .world()
                .get_resource::<crate::ResilientWebSaveBackend>()
                .filter(|backend| {
                    backend.namespace().is_none()
                        || (backend.namespace() == Some(config.namespace())
                            && backend.role().is_none_or(|role| role == config.role()))
                })
                .cloned();
            if let Some(backend) = installed {
                self.world_mut()?
                    .resource_mut::<SaveManager<T>>()
                    .open_with_backend(config, backend)?;
                return Ok(self);
            }
        }
        self.world_mut()?
            .resource_mut::<SaveManager<T>>()
            .open(config)?;
        Ok(self)
    }
}

#[derive(Resource)]
struct PollsSlots<T>(PhantomData<fn() -> T>);

fn install_slots<T: Schema>(app: &mut App) -> Result<(), PluginError> {
    install_manager::<T, PlatformBackend>(app)
}
fn install_manager<T: Schema, B: ManagedBackend>(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<SaveManager<T, B>>()?;
    if !app
        .world()
        .contains_resource::<PollsSlots<SaveManager<T, B>>>()
    {
        app.add_systems(
            CoreStage::TaskUpdate,
            |time: Res<RealTime>, mut manager: ResMut<SaveManager<T, B>>| {
                manager.poll(time.delta);
            },
        )?;
        close::register::<T, B>(app)?;
        app.insert_resource(PollsSlots::<SaveManager<T, B>>(PhantomData))?;
    }
    Ok(())
}

type InstallSlots = fn(&mut App) -> Result<(), PluginError>;

/// Installs [`crate::SettingsRegistry`] and polls a named [`SaveManager`] for each configured schema
/// with unscaled time.
#[derive(Default)]
pub struct SavePlugin {
    schemas: BTreeMap<TypeId, InstallSlots>,
}

impl SavePlugin {
    /// Install polling and close handling for a custom backend manager. Detached
    /// slots remain the responsibility of their individual owners.
    #[must_use]
    pub fn with_backend_slots<T: Schema, B: ManagedBackend>(mut self) -> Self {
        self.schemas
            .insert(TypeId::of::<SaveManager<T, B>>(), install_manager::<T, B>);
        self
    }

    #[must_use]
    pub fn with_slots<T: Schema>(mut self) -> Self {
        self.schemas
            .insert(TypeId::of::<SaveManager<T>>(), install_slots::<T>);
        self
    }
}

impl Plugin for SavePlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.save"), PluginCategory::Service)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::ConfirmedTickOnly);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<crate::SettingsRegistry>()?;
        for install in self.schemas.values() {
            install(app)?;
        }
        Ok(())
    }
}

impl<T> SaveManagerConfig<T> {
    /// Select per-slot payload and collection limits for the entire session.
    #[must_use]
    pub fn with_limits(mut self, limits: crate::SaveLimits) -> Self {
        self.limits = limits.bounded();
        self
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    fn check_role(&self, expected: &str) -> Result<(), SaveError> {
        if self.role() != expected {
            return Err(SaveError::WrongSlotRole {
                slot: self.slot.as_str().to_owned(),
                expected: expected.to_owned(),
                actual: self.role().to_owned(),
            });
        }
        Ok(())
    }

    /// Selects the storage role (for example `"game"` or `"settings"`).
    /// Each role gets a desktop save directory or an IndexedDB database on Web.
    #[must_use]
    pub fn with_role(mut self, role: impl Into<Arc<str>>) -> Self {
        self.role = role.into();
        self
    }

    #[must_use]
    pub fn with_merge(mut self, merge: impl SaveMerge<T>) -> Self {
        self.merge = Some(Arc::new(merge));
        self
    }

    #[must_use]
    pub fn with_startup_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.startup_timeout = timeout;
        self
    }
}

/// Durable storage coordinates for a managed save slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveStorageIdentity {
    pub namespace: Arc<str>,
    pub role: Arc<str>,
    pub backend: &'static str,
}

/// Unified observable lifecycle of the most recent write/delete request across desktop and Web.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SaveRequestState {
    #[default]
    Idle,
    Accepted,
    Opening,
    Writing,
    /// The original submission can still commit. Recovery retains its identity.
    Indeterminate {
        operation_id: SaveOperationId,
        cause: crate::SaveRecoveryCause,
        reason: String,
    },
    Retrying {
        reason: String,
    },
    Committed(crate::SaveCommitReceipt),
    Rejected(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveSlotStatus {
    Loading,
    Ready,
    Saving,
    ReadOnly(String),
    Error(String),
}

impl SaveSlotStatus {
    fn from_error(error: &SaveError) -> Self {
        match error {
            SaveError::PermissionDenied | SaveError::QuotaExceeded { .. } => {
                Self::ReadOnly(error.to_string())
            }
            _ => Self::Error(error.to_string()),
        }
    }
}

const RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(any(test, not(any(unix, windows))))]
struct StartupDeadline(Option<Duration>);

#[cfg(any(test, not(any(unix, windows))))]
impl StartupDeadline {
    fn expired(&mut self, real_delta: Duration) -> bool {
        self.0.as_mut().is_some_and(|remaining| {
            *remaining = remaining.saturating_sub(real_delta);
            remaining.is_zero()
        })
    }
}

#[cfg(test)]
mod tests;

// The latest accepted request owns the wait budget across open, recovery and
// transaction tasks. Superseding a queued value starts a new budget.
#[cfg(any(test, not(any(unix, windows))))]
#[derive(Default)]
struct WriteWait {
    request: u64,
    age: Option<Duration>,
}
#[cfg(any(test, not(any(unix, windows))))]
impl WriteWait {
    fn accept(&mut self) {
        self.request = self.request.wrapping_add(1);
        self.age = Some(Duration::ZERO);
    }
    fn advance(&mut self, delta: Duration) {
        if let Some(age) = &mut self.age {
            *age = age.saturating_add(delta);
        }
    }
    fn complete(&mut self, request: u64) {
        if request == self.request {
            self.age = None;
        }
    }
    fn timed_out(&self, budget: Duration) -> bool {
        self.age.is_some_and(|age| age >= budget)
    }
}
#[test]
fn write_wait_spans_open_and_recovery_until_request_completion() {
    let mut wait = WriteWait::default();
    let budget = Duration::from_secs(2);
    let opening = wait.request;
    wait.advance(budget);
    assert!(!wait.timed_out(Duration::ZERO));
    wait.accept();
    wait.advance(budget / 2);
    wait.complete(opening);
    wait.advance(budget / 2);
    assert!(wait.timed_out(budget));
    let active = wait.request;
    wait.accept();
    assert!(!wait.timed_out(budget));
    wait.advance(budget);
    wait.complete(active);
    assert!(wait.timed_out(budget));
    wait.complete(wait.request);
    assert!(!wait.timed_out(Duration::ZERO));
}
