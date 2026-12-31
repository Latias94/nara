//! Keep each warning across queued writes and Web access probes until the slot settles.
use nara::{
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::{Resource, World},
    save::prelude::*,
};

use super::settings::{self, SettingsSnapshot};
use crate::campaign::Campaign;

#[derive(Clone, Default, PartialEq, Eq, Resource)]
pub(super) struct SaveWarnings {
    progress: SlotWarning,
    settings: SlotWarning,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct SlotWarning {
    text: Option<String>,
    needs_retry_access: bool,
}

impl SlotWarning {
    fn failure(&mut self, label: &str, failure: SaveFailure) {
        // A transient probe publishes Error without quota details. Only a new
        // non-quota read-only decision replaces the previous access restriction.
        if failure.quota_exceeded || matches!(failure.status, SaveSlotStatus::ReadOnly(_)) {
            self.needs_retry_access = failure.quota_exceeded;
        }
        let text = if failure.quota_exceeded {
            let mut details = Vec::new();
            if let Some(bytes) = failure.required_bytes {
                details.push(format!("{} KiB needed", bytes.div_ceil(1024)));
            }
            if let Some(bytes) = failure.available_bytes {
                details.push(format!("{} KiB free", bytes / 1024));
            }
            let mut message = format!("{label} storage is full.");
            if !details.is_empty() {
                message.push_str(&format!("\n{}.", details.join(", ")));
            }
            message
        } else if matches!(failure.status, SaveSlotStatus::ReadOnly(_)) {
            format!("{label} storage is read-only.")
        } else {
            format!("{label} could not load or save.")
        };
        self.text = Some(text);
    }
}

impl SaveWarnings {
    pub(super) fn observe<T: nara::reflect::Schema, B: nara::save::manager::ManagedBackend>(
        &mut self,
        slot: &mut ManagedSaveSlot<T, B>,
    ) {
        let (warning, label) = match slot.key().as_str() {
            crate::campaign::PROGRESS_SLOT => (&mut self.progress, "Progress"),
            settings::SAVE_SLOT => (&mut self.settings, "Settings"),
            _ => return,
        };
        for event in slot.drain_events() {
            if let SaveLifecycleEvent::Failed(_, failure) = event {
                warning.failure(label, failure);
            }
        }
        // Acknowledge the deferred desktop error once the game owns recovery.
        // The rejected request still fails close until a replacement succeeds,
        // including when close itself finishes polling the retry.
        #[cfg(not(target_arch = "wasm32"))]
        if warning.needs_retry_access {
            slot.acknowledge_quota_rejection();
        }
        #[cfg(target_arch = "wasm32")]
        if slot.access_denied() {
            warning.needs_retry_access = false;
        }
        if matches!(slot.status(), SaveSlotStatus::Ready)
            && !slot.has_pending_write()
            && !matches!(slot.request_state(), SaveRequestState::Rejected(_))
        {
            *warning = SlotWarning::default();
        }
    }

    pub(super) fn can_retry(&self) -> bool {
        self.progress.needs_retry_access || self.settings.needs_retry_access
    }

    pub(super) fn message(&self) -> String {
        let mut lines: Vec<_> = [self.progress.text.as_deref(), self.settings.text.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        if self.can_retry() {
            lines.push("Free up space, then select Retry Save.");
        }
        lines.join("\n")
    }
}

pub(super) fn refresh(world: &mut World) {
    world.init_resource::<SaveWarnings>();
    world.resource_scope(|world, mut warnings: nara::ecs::Mut<SaveWarnings>| {
        if let Some(slot) = &mut world.resource_mut::<Campaign>().save {
            warnings.observe(slot);
        }
        if let Some(mut slot) = world.get_resource_mut::<ManagedSaveSlot<SettingsSnapshot>>() {
            warnings.observe(&mut slot);
        }
    });
}

pub(super) fn retry(world: &mut World) -> SystemResult {
    let Some(warnings) = world.get_resource::<SaveWarnings>() else {
        return Ok(());
    };
    let progress = warnings.progress.needs_retry_access;
    let settings = warnings.settings.needs_retry_access;
    if progress {
        let mut campaign = world.resource_mut::<Campaign>();
        #[cfg(target_arch = "wasm32")]
        if let Some(slot) = &mut campaign.save {
            super::web::retry_access(slot);
        }
        campaign.retry_save();
    }
    if settings {
        #[cfg(target_arch = "wasm32")]
        if let Some(mut slot) = world.get_resource_mut::<ManagedSaveSlot<SettingsSnapshot>>() {
            super::web::retry_access(&mut slot);
        }
        settings::retry_save(world)?;
    }
    Ok(())
}

#[cfg(test)]
impl SaveWarnings {
    pub(in crate::desktop) fn dual_quota() -> Self {
        let mut warnings = Self::default();
        for (slot, label) in [
            (&mut warnings.progress, "Progress"),
            (&mut warnings.settings, "Settings"),
        ] {
            slot.failure(
                label,
                SaveFailure {
                    quota_exceeded: true,
                    required_bytes: Some(2049),
                    available_bytes: Some(1024),
                    status: SaveSlotStatus::ReadOnly(String::new()),
                    request_state: SaveRequestState::Rejected(String::new()),
                },
            );
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_probe_errors_preserve_retry_through_partial_recovery() {
        use nara::save::MemorySaveBackend;
        for error in [
            SaveError::Aborted,
            SaveError::Blocked,
            SaveError::InitializationTimedOut,
        ] {
            let mut warnings = SaveWarnings::dual_quota();
            warnings.settings.failure(
                "Settings",
                SaveFailure {
                    quota_exceeded: false,
                    required_bytes: None,
                    available_bytes: None,
                    status: SaveSlotStatus::Error(error.to_string()),
                    request_state: SaveRequestState::Rejected(error.to_string()),
                },
            );
            let backend = MemorySaveBackend::default();
            let mut progress = ManagedSaveSlot::with_store_blocking(
                crate::campaign::progress_config(crate::campaign::PROGRESS_SLOT).unwrap(),
                SaveStore::with_backend(backend.clone()),
            );
            progress
                .checkpoint_blocking(Campaign::default().progress)
                .unwrap();
            warnings.observe(&mut progress);
            assert!(warnings.can_retry());
            assert!(!warnings.progress.needs_retry_access);
            assert!(
                warnings
                    .message()
                    .starts_with("Settings could not load or save.")
            );
            let mut settings = ManagedSaveSlot::with_store_blocking(
                settings::save_config().unwrap(),
                SaveStore::with_backend(backend),
            );
            settings
                .checkpoint(SettingsSnapshot::from(&settings::Settings::default()))
                .unwrap();
            warnings.observe(&mut settings);
            assert!(warnings.can_retry());
            settings.flush_blocking().unwrap();
            warnings.observe(&mut settings);
            assert!(!warnings.can_retry());
            assert!(warnings.message().is_empty());
        }
    }

    #[test]
    fn repeated_quota_rejection_preserves_the_live_best_until_commit() {
        use crate::campaign::{PROGRESS_SLOT, SaveSnapshot, progress_config};
        use nara::save::{MemorySaveBackend, MemorySaveFault};
        let backend = MemorySaveBackend::default();
        let store = || SaveStore::with_backend(backend.clone());
        let mut slot =
            ManagedSaveSlot::with_store_blocking(progress_config(PROGRESS_SLOT).unwrap(), store());
        let mut warnings = SaveWarnings::default();
        let mut campaign = Campaign::default();
        for seconds in [9, 5] {
            campaign.clear(std::time::Duration::from_secs(seconds));
            backend
                .fail_next_commit(MemorySaveFault::QuotaExceeded)
                .unwrap();
            assert!(matches!(
                slot.checkpoint_blocking(campaign.progress),
                Err(SaveError::QuotaExceeded { .. })
            ));
            warnings.observe(&mut slot);
            assert_eq!(
                warnings.message(),
                "Progress storage is full.\nFree up space, then select Retry Save."
            );
            assert!(!slot.has_pending_write());
            assert!(slot.last_receipt().is_none());
        }
        slot.checkpoint(campaign.progress).unwrap();
        warnings.observe(&mut slot);
        assert!(warnings.can_retry());
        slot.flush_blocking().unwrap();
        warnings.observe(&mut slot);
        assert_eq!(warnings.message(), "");
        assert!(!warnings.can_retry());
        assert_eq!(
            store()
                .load::<SaveSnapshot>(PROGRESS_SLOT)
                .unwrap()
                .sector_one_best_ms,
            Some(5_000)
        );
    }

    #[test]
    fn quota_details_round_required_up_and_free_down_without_relying_on_error_text() {
        let mut warnings = SaveWarnings::default();
        for (quota_exceeded, required_bytes, available_bytes, expected) in [
            (
                true,
                Some(2049),
                Some(1536),
                "Settings storage is full.\n3 KiB needed, 1 KiB free.",
            ),
            (
                true,
                Some(10),
                None,
                "Settings storage is full.\n1 KiB needed.",
            ),
            (
                true,
                None,
                Some(0),
                "Settings storage is full.\n0 KiB free.",
            ),
            (false, None, None, "Settings storage is read-only."),
        ] {
            let failure = SaveFailure {
                quota_exceeded,
                required_bytes,
                available_bytes,
                status: SaveSlotStatus::ReadOnly("storage full".into()),
                request_state: SaveRequestState::Rejected(String::new()),
            };
            warnings.settings.failure("Settings", failure);
            assert_eq!(warnings.can_retry(), quota_exceeded);
            let suffix = if quota_exceeded {
                "\nFree up space, then select Retry Save."
            } else {
                ""
            };
            assert_eq!(warnings.message(), format!("{expected}{suffix}"));
        }
    }
}
