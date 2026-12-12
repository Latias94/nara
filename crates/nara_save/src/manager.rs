//! Typed, game-owned checkpoint slots for desktop and the browser.
//!
//! Install [`SavePlugin`] with the save schema types your game uses. Open named slots in each
//! [`SaveManager<T>`] resource. The plugin polls storage during `CoreStage::TaskUpdate`, including
//! while gameplay is paused. Read the latest verified `snapshot()` and submit a complete snapshot
//! with `checkpoint(value)`. Use `status()` for startup and `last_receipt()` for confirmation.
//! Desktop writes can complete during the call. Browser writes complete after polling.
//!
//! ```
//! # use nara_reflect::Schema;
//! use bevy_ecs::error::Result as EcsResult;
//! use nara_app::App;
//! use nara_save::prelude::*;
//!
//! fn install<T: Schema + Clone>(app: &mut App, config: SaveManagerConfig<T>) -> EcsResult {
//!     app.add_plugin(SavePlugin::default().with_slots::<T>())?;
//!     app.world_mut()?.resource_mut::<SaveManager<T>>().open(config)?;
//!     Ok(())
//! }
//! ```

use std::{
    any::TypeId,
    collections::{BTreeMap, btree_map::Entry},
    sync::Arc,
    time::Duration,
};

use bevy_ecs::prelude::{Res, ResMut, Resource};
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RealTime,
};
use nara_core::DocumentId;
use nara_reflect::Schema;

use crate::{LoadedSaveSlot, SaveCommitRequest, SaveError, SaveOperationId, SaveSlotKey};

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

type PrepareMigration = dyn Fn(LoadedSaveSlot, SaveSlotKey, SaveOperationId) -> Result<Option<SaveCommitRequest>, SaveError>
    + Send
    + Sync;

#[derive(Clone)]
pub struct SaveManagerConfig<T> {
    pub project_id: DocumentId,
    pub slot: SaveSlotKey,
    /// How long Web startup may block on the initial snapshot. `None` waits for the load.
    pub startup_timeout: Option<Duration>,
    merge: Arc<dyn SaveMerge<T>>,
    migration: Option<Arc<PrepareMigration>>,
}

impl<T: Clone> SaveManagerConfig<T> {
    pub fn new(project_id: DocumentId, slot: SaveSlotKey) -> Self {
        Self {
            project_id,
            slot,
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
        self.migration = Some(Arc::new(move |loaded, slot, operation| {
            loaded.migration_request(slot, operation, &migrate)
        }));
        self
    }
}

/// Multiple named checkpoint slots sharing one save schema and project identity.
#[derive(Resource)]
pub struct SaveManager<T> {
    project_id: Option<DocumentId>,
    slots: BTreeMap<String, ManagedSaveSlot<T>>,
}

impl<T> Default for SaveManager<T> {
    fn default() -> Self {
        Self {
            project_id: None,
            slots: BTreeMap::new(),
        }
    }
}

impl<T: Schema + Clone> SaveManager<T> {
    /// Opens a new named slot with the platform backend, or returns the already open slot.
    /// Rejects opening a slot for a different `project_id` on the same manager.
    pub fn open(
        &mut self,
        config: SaveManagerConfig<T>,
    ) -> Result<&mut ManagedSaveSlot<T>, SaveError> {
        if let Some(bound) = self.project_id
            && bound != config.project_id
        {
            return Err(SaveError::InvalidAppId(config.project_id.to_string()));
        }
        match self.slots.entry(config.slot.as_str().to_owned()) {
            Entry::Occupied(entry) => {
                if entry.get().project_id() != config.project_id {
                    return Err(SaveError::InvalidAppId(config.project_id.to_string()));
                }
                self.project_id.get_or_insert(config.project_id);
                Ok(entry.into_mut())
            }
            Entry::Vacant(entry) => {
                let project_id = config.project_id;
                let slot = ManagedSaveSlot::new(config)?;
                self.project_id.get_or_insert(project_id);
                Ok(entry.insert(slot))
            }
        }
    }

    /// Registers an explicitly constructed slot with the manager.
    pub fn insert(&mut self, slot: ManagedSaveSlot<T>) -> Option<ManagedSaveSlot<T>> {
        self.project_id.get_or_insert(slot.project_id());
        self.slots.insert(slot.key().as_str().to_owned(), slot)
    }

    pub fn get(&self, name: &str) -> Option<&ManagedSaveSlot<T>> {
        self.slots.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut ManagedSaveSlot<T>> {
        self.slots.get_mut(name)
    }

    pub fn poll(&mut self, real_delta: Duration) {
        for slot in self.slots.values_mut() {
            slot.poll(real_delta);
        }
    }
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
        self.schemas.insert(TypeId::of::<T>(), |app| {
            app.init_resource::<SaveManager<T>>()?;
            app.add_systems(
                CoreStage::TaskUpdate,
                |time: Res<RealTime>, mut manager: ResMut<SaveManager<T>>| {
                    manager.poll(time.delta);
                },
            )?;
            Ok(())
        });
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
