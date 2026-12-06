use std::time::Duration;

const RESTORE_DEADLINE: Duration = Duration::from_secs(5);

/// The boot gate and the storage baseline have independent lifetimes. After the gate opens,
/// the original task still owns the selected backend until the read and any import complete.
pub(super) enum InitialSave<T> {
    Loading,
    PendingRecovery,
    Ready { result: T, after_timeout: bool },
    Applied,
}

impl<T> InitialSave<T> {
    pub(super) fn complete(&mut self, result: T) {
        *self = Self::Ready {
            result,
            after_timeout: self.pending_recovery(),
        };
    }

    pub(super) fn take(&mut self, elapsed: Duration) -> Option<(T, bool)> {
        if matches!(self, Self::Loading) && elapsed >= RESTORE_DEADLINE {
            *self = Self::PendingRecovery;
        }
        if matches!(self, Self::Ready { .. })
            && let Self::Ready {
                result,
                after_timeout,
            } = std::mem::replace(self, Self::Applied)
        {
            return Some((result, after_timeout));
        }
        None
    }

    pub(super) fn blocks_input(&self) -> bool {
        matches!(self, Self::Loading)
    }

    pub(super) fn pending_recovery(&self) -> bool {
        matches!(self, Self::PendingRecovery)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use nara::save::{
        MemorySaveBackend, SaveBackend, SaveCommitRequest, SaveMutation, SaveOperationId,
        SaveSlotKey,
    };

    use super::*;

    #[test]
    fn startup_deadline_releases_input_during_initial_read_without_installing_a_writer() {
        let mut startup = InitialSave::Loading;
        let selected = MemorySaveBackend::default();
        let key = SaveSlotKey::new("progress").unwrap();
        // The selected store is already in use, and the timed-out slot cannot get a writer yet.
        let receipt = nara::tasks::block_on(selected.commit(SaveCommitRequest::new(
            key.clone(),
            None,
            SaveOperationId(1),
            SaveMutation::Delete,
        )))
        .unwrap();
        assert!(
            startup
                .take(RESTORE_DEADLINE - Duration::from_millis(1))
                .is_none()
        );
        assert!(startup.blocks_input());
        assert!(startup.take(RESTORE_DEADLINE).is_none());
        assert!(!startup.blocks_input());
        assert!(startup.pending_recovery());
        assert!(startup.take(RESTORE_DEADLINE * 2).is_none());

        let baseline = nara::tasks::block_on(selected.load_slot(&key))
            .unwrap()
            .unwrap();
        startup.complete((selected, baseline));
        let ((backend, baseline), after_timeout) = startup.take(RESTORE_DEADLINE * 2).unwrap();
        assert!(after_timeout);
        assert!(!startup.pending_recovery());
        assert_eq!(baseline.revision, receipt.revision);
        assert_eq!(
            nara::tasks::block_on(backend.inspect_operation(&key, receipt.operation_id)).unwrap(),
            Some(receipt)
        );
        assert!(startup.take(RESTORE_DEADLINE * 3).is_none());
    }
}
