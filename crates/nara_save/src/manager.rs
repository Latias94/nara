//! Typed, game-owned checkpoint slots for desktop and the browser.
//!
//! Insert a [`ManagedSaveSlot<T>`](ManagedSaveSlot) into the ECS world with `new(config)`. Call
//! `poll(real_time.delta)` in `CoreStage::TaskUpdate` so recovery continues while gameplay is
//! paused. Read the most recent verified `snapshot()` and submit a complete snapshot with
//! `checkpoint(value)` when gameplay reaches a checkpoint. Use `status()` to gate startup and
//! display storage notices. Desktop checkpoints can complete during the call. Browser writes are
//! acknowledged after `poll` observes their transaction receipts.
//!
//! ```
//! # use nara_reflect::Schema;
//! use bevy_ecs::{error::Result as EcsResult, prelude::{Res, ResMut}};
//! use nara_app::{App, CoreStage, RealTime};
//! use nara_save::prelude::*;
//!
//! fn install<T: Schema + Clone>(app: &mut App, config: SaveManagerConfig<T>) -> EcsResult {
//!     app.insert_resource(ManagedSaveSlot::new(config)?)?;
//!     app.add_systems(
//!         CoreStage::TaskUpdate,
//!         |time: Res<RealTime>, mut slot: ResMut<ManagedSaveSlot<T>>| slot.poll(time.delta),
//!     )?;
//!     Ok(())
//! }
//! ```

use std::{sync::Arc, time::Duration};

use nara_core::DocumentId;

use crate::{SaveError, SaveSlotKey};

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

#[derive(Clone)]
pub struct SaveManagerConfig<T> {
    pub project_id: DocumentId,
    pub slot: SaveSlotKey,
    /// How long Web startup may block on the initial snapshot. `None` waits for the load.
    pub startup_timeout: Option<Duration>,
    merge: Arc<dyn SaveMerge<T>>,
}

impl<T: Clone> SaveManagerConfig<T> {
    pub fn new(project_id: DocumentId, slot: SaveSlotKey) -> Self {
        Self {
            project_id,
            slot,
            startup_timeout: Some(Duration::from_secs(5)),
            merge: Arc::new(LastWriteWins),
        }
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
