use std::{sync::Arc, time::Duration};

use bevy_ecs::resource::Resource;
use nara_app::tasks::block_on;
use nara_reflect::Schema;

use super::{RETRY_INTERVAL, SaveManagerConfig, SaveSlotStatus, session::Session};
use crate::{
    FileSaveBackend, SaveBackend, SaveCommitReceipt, SaveError, SaveOperationId, SaveSlotKey,
    SaveStore,
};

/// A typed checkpoint slot using the platform's per-user directory by default.
#[derive(Resource)]
pub struct DesktopSaveSlot<T, B = FileSaveBackend> {
    namespace: Arc<str>,
    session: Session<T, B>,
    retry_in: Duration,
}

impl<T: Schema + Clone> DesktopSaveSlot<T> {
    pub fn new(config: SaveManagerConfig<T>) -> Result<Self, SaveError> {
        let store = SaveStore::for_app(config.namespace())?;
        Ok(Self::with_store(config, store))
    }
}

impl<T: Schema + Clone, B: SaveBackend> DesktopSaveSlot<T, B> {
    /// Observes the slot in a caller-supplied store. Load errors are available via `status()`.
    pub fn with_store(config: SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        let mut slot = Self {
            namespace: Arc::clone(&config.namespace),
            session: Session::new_blocking(&config, store),
            retry_in: Duration::ZERO,
        };
        let _ = slot.advance();
        slot
    }

    /// Retries outstanding work. Drive with unscaled frame time even during a gameplay pause.
    pub fn poll(&mut self, real_delta: Duration) {
        self.retry_in = self.retry_in.saturating_sub(real_delta);
        if self.retry_in.is_zero() && self.session.needs_retry() {
            let _ = self.advance();
        }
    }

    pub fn status(&self) -> &SaveSlotStatus {
        &self.session.view.status
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn has_pending_write(&self) -> bool {
        self.session.has_pending_write()
    }

    pub fn key(&self) -> &SaveSlotKey {
        &self.session.key
    }

    /// The last verified snapshot, including a merge that has since committed.
    pub fn snapshot(&self) -> Option<&T> {
        self.session.view.snapshot.as_deref()
    }

    /// Shares the snapshot so consumers can compare its identity across polls.
    pub fn shared_snapshot(&self) -> Option<std::sync::Arc<T>> {
        self.session.view.snapshot.clone()
    }

    /// The last confirmed write from this manager, if any.
    pub fn last_receipt(&self) -> Option<SaveCommitReceipt> {
        self.session.view.receipt
    }

    /// Submits a complete snapshot. A recent write can still be under recovery if this fails.
    pub fn checkpoint(&mut self, value: T) -> Result<(), SaveError> {
        self.session.queue(value, false);
        self.advance()
    }

    /// Commits a tombstone against the observed slot revision.
    pub fn delete(&mut self) -> Result<(), SaveError> {
        self.session.queue_delete(false);
        self.advance()
    }

    fn advance(&mut self) -> Result<(), SaveError> {
        self.retry_in = RETRY_INTERVAL;
        block_on(self.session.advance(|_| SaveOperationId::generate(), false))
    }
}
