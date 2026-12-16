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
//! fn install<T: Schema + Clone>(app: &mut App, config: SaveManagerConfig<T>) -> EcsResult {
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
    LoadedSaveSlot, SaveCommitRequest, SaveError, SaveLocation, SaveOperationId, SaveSlotKey,
    normalize_app_id, wire::SaveSchema,
};

#[cfg(any(unix, windows))]
mod desktop;
mod session;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
mod web;

#[cfg(any(unix, windows))]
pub use desktop::DesktopSaveSlot;
#[cfg(any(unix, windows))]
pub use desktop::DesktopSaveSlot as ManagedSaveSlot;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
pub use web::WebSaveSlot as ManagedSaveSlot;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
pub use web::{WebSaveSlot, notify_web_save_status};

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
pub struct SaveManagerConfig<T> {
    namespace: Arc<str>,
    role: Arc<str>,
    pub slot: SaveSlotKey,
    pub limits: crate::SaveLimits,
    /// How long Web startup may block on the initial snapshot. `None` waits for the load.
    pub startup_timeout: Option<Duration>,
    merge: Arc<dyn SaveMerge<T>>,
    migration: Option<Arc<PrepareMigration>>,
}

impl<T: Clone> SaveManagerConfig<T> {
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
            merge: Arc::new(LastWriteWins),
            migration: None,
        }
    }
}

impl<T: Schema> SaveManagerConfig<T> {
    /// Converts a verified older schema and commits it with the original snapshot as backup.
    /// As in [`crate::SaveStore::commit_migration_async`], `Old` must match the stored version,
    /// wire hash, and typed codec. The hook should be deterministic and free of side effects.
    #[must_use]
    pub fn with_migration<Old: Schema>(
        mut self,
        migrate: impl Fn(Old) -> Result<T, SaveError> + Send + Sync + 'static,
    ) -> Self {
        self.migration = Some(Arc::new(move |loaded, slot, operation, schema| {
            loaded.migration_request_with_schema(slot, operation, &migrate, schema)
        }));
        self
    }
}

/// Multiple named checkpoint slots sharing one save schema and project identity.
#[derive(Resource)]
pub struct SaveManager<T> {
    namespace: Option<Arc<str>>,
    slots: BTreeMap<String, ManagedSaveSlot<T>>,
}

impl<T> Default for SaveManager<T> {
    fn default() -> Self {
        Self {
            namespace: None,
            slots: BTreeMap::new(),
        }
    }
}

impl<T: Schema + Clone> SaveManager<T> {
    /// Opens a new named slot with the platform backend, or returns the already open slot.
    /// Each manager is bound to the namespace of its first successful registration.
    pub fn open(
        &mut self,
        config: SaveManagerConfig<T>,
    ) -> Result<&mut ManagedSaveSlot<T>, SaveError> {
        self.check_namespace(config.namespace())?;
        match self.slots.entry(config.slot.as_str().to_owned()) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let namespace = Arc::clone(&config.namespace);
                let slot = ManagedSaveSlot::new(config)?;
                self.namespace.get_or_insert(namespace);
                Ok(entry.insert(slot))
            }
        }
    }

    /// Opens a new named slot backed by an explicit browser backend, or returns the already open slot.
    #[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
    pub fn open_with_backend(
        &mut self,
        config: SaveManagerConfig<T>,
        backend: crate::ResilientWebSaveBackend,
    ) -> Result<&mut ManagedSaveSlot<T>, SaveError> {
        self.check_namespace(config.namespace())?;
        match self.slots.entry(config.slot.as_str().to_owned()) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let namespace = Arc::clone(&config.namespace);
                let slot = WebSaveSlot::with_backend(config, backend)?;
                self.namespace.get_or_insert(namespace);
                Ok(entry.insert(slot))
            }
        }
    }

    /// Registers an explicitly constructed slot. An occupied name requires [`Self::replace`].
    pub fn try_insert(&mut self, slot: ManagedSaveSlot<T>) -> Result<(), SaveError> {
        self.check_namespace(slot.namespace())?;
        match self.slots.entry(slot.key().as_str().to_owned()) {
            Entry::Occupied(entry) => Err(SaveError::SlotAlreadyRegistered(entry.key().clone())),
            Entry::Vacant(entry) => {
                self.namespace
                    .get_or_insert_with(|| Arc::from(slot.namespace()));
                entry.insert(slot);
                Ok(())
            }
        }
    }

    /// Installs a slot in the same namespace and returns the displaced slot with its pending I/O.
    /// The caller can keep polling the returned slot to settle any outstanding checkpoint.
    pub fn replace(
        &mut self,
        slot: ManagedSaveSlot<T>,
    ) -> Result<Option<ReplacedSaveSlot<T>>, SaveError> {
        self.check_namespace(slot.namespace())?;
        self.namespace
            .get_or_insert_with(|| Arc::from(slot.namespace()));
        Ok(self
            .slots
            .insert(slot.key().as_str().to_owned(), slot)
            .map(|slot| ReplacedSaveSlot {
                had_pending_write: slot.has_pending_write(),
                slot,
            }))
    }

    fn check_namespace(&self, namespace: &str) -> Result<(), SaveError> {
        if let Some(bound) = self.namespace.as_deref()
            && bound != namespace
        {
            return Err(SaveError::WrongNamespace {
                expected: bound.to_owned(),
                actual: namespace.to_owned(),
            });
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&ManagedSaveSlot<T>> {
        self.slots.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut ManagedSaveSlot<T>> {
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

    #[must_use]
    pub fn status(&self, name: &str) -> Option<&SaveSlotStatus> {
        self.get(name).map(ManagedSaveSlot::status)
    }

    #[must_use]
    pub fn is_ready(&self, name: &str) -> bool {
        self.status(name) == Some(&SaveSlotStatus::Ready)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &ManagedSaveSlot<T>)> {
        self.slots.iter().map(|(name, slot)| (name.as_str(), slot))
    }

    pub fn slot_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.slots.keys().map(String::as_str)
    }

    pub fn poll(&mut self, real_delta: Duration) {
        for slot in self.slots.values_mut() {
            slot.poll(real_delta);
        }
    }
}

pub struct ReplacedSaveSlot<T> {
    pub slot: ManagedSaveSlot<T>,
    /// A write was queued or awaiting confirmation when this slot left the manager.
    pub had_pending_write: bool,
}

/// Registers and polls typed save slots from independent game modules.
pub trait SaveAppExt {
    /// Opens the slot once and shares one poll system per schema.
    fn register_save_slot<T: Schema + Clone>(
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
    fn register_save_slot<T: Schema + Clone>(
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

fn install_slots<T: Schema + Clone>(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<SaveManager<T>>()?;
    if !app.world().contains_resource::<PollsSlots<T>>() {
        app.add_systems(
            CoreStage::TaskUpdate,
            |time: Res<RealTime>, mut manager: ResMut<SaveManager<T>>| {
                manager.poll(time.delta);
            },
        )?;
        app.insert_resource(PollsSlots::<T>(PhantomData))?;
    }
    Ok(())
}

type InstallSlots = fn(&mut App) -> Result<(), PluginError>;

/// Installs a named [`SaveManager`] and polls it with unscaled time for each configured schema.
#[derive(Default)]
pub struct SavePlugin {
    schemas: BTreeMap<TypeId, InstallSlots>,
}

impl SavePlugin {
    #[must_use]
    pub fn with_slots<T: Schema + Clone>(mut self) -> Self {
        self.schemas.insert(TypeId::of::<T>(), install_slots::<T>);
        self
    }
}

impl Plugin for SavePlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.save"), PluginCategory::Service);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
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

    /// Selects the storage role (for example `"game"` or `"settings"`).
    /// On Web this picks the IndexedDB database role and matches a host-installed backend.
    #[must_use]
    pub fn with_role(mut self, role: impl Into<Arc<str>>) -> Self {
        self.role = role.into();
        self
    }

    #[must_use]
    pub fn with_merge(mut self, merge: impl SaveMerge<T>) -> Self {
        self.merge = Arc::new(merge);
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
            SaveError::PermissionDenied | SaveError::QuotaExceeded => {
                Self::ReadOnly(error.to_string())
            }
            _ => Self::Error(error.to_string()),
        }
    }
}

const RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(any(
    test,
    all(feature = "web-save", target_arch = "wasm32", target_os = "unknown")
))]
struct StartupDeadline(Option<Duration>);

#[cfg(any(
    test,
    all(feature = "web-save", target_arch = "wasm32", target_os = "unknown")
))]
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
