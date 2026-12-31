//! A failed replay says nothing about the first submission.
use super::*;

type Commit = Result<SaveCommitReceipt, SaveError>;

/// Last observation or replay failure. This never implies the original write failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SaveRecoveryCause {
    AwaitingReceipt,
    #[cfg(any(unix, windows))]
    Io(std::io::ErrorKind),
    Backend,
    Aborted,
    QuotaExceeded,
    PermissionDenied,
    Conflict {
        current_revision: Option<SaveRevision>,
    },
    Other,
}

pub(crate) enum Recovery {
    Committed(SaveCommitReceipt),
    DefinitivelyRejected(SaveError),
    AwaitingReceipt {
        operation_id: SaveOperationId,
    },
    Indeterminate {
        operation_id: SaveOperationId,
        replay_eligible: bool,
        last_error: SaveError,
    },
}

impl Recovery {
    pub(crate) fn fresh(result: Commit) -> Self {
        match result {
            Ok(receipt) => Self::Committed(receipt),
            Err(
                SaveError::Indeterminate { operation_id }
                | SaveError::ReceiptPresentButUnconfirmed { operation_id },
            ) => Self::AwaitingReceipt { operation_id },
            Err(error) => Self::DefinitivelyRejected(error),
        }
    }

    // Absence permits replay only after a matching revision read. A changed
    // revision requires one final observation before reporting a conflict.
    fn observe(
        id: SaveOperationId,
        result: Result<Option<SaveCommitReceipt>, SaveError>,
        expected: Option<SaveRevision>,
        current: Option<SaveRevision>,
    ) -> Self {
        match result {
            Ok(Some(receipt)) => Self::Committed(receipt),
            Err(SaveError::ReceiptPresentButUnconfirmed { .. }) => {
                Self::AwaitingReceipt { operation_id: id }
            }
            Ok(None) => {
                let unchanged = match expected {
                    Some(revision) => current == Some(revision),
                    None => current.is_none_or(|current| current.revision == 0),
                };
                if !unchanged {
                    return Self::DefinitivelyRejected(SaveError::Conflict {
                        current_revision: current,
                    });
                }
                Self::Indeterminate {
                    operation_id: id,
                    replay_eligible: true,
                    last_error: SaveError::Indeterminate { operation_id: id },
                }
            }
            Err(last_error) => Self::Indeterminate {
                operation_id: id,
                replay_eligible: false,
                last_error,
            },
        }
    }

    pub(crate) fn cause(&self) -> SaveRecoveryCause {
        let Self::Indeterminate { last_error, .. } = self else {
            return SaveRecoveryCause::AwaitingReceipt;
        };
        match last_error {
            #[cfg(any(unix, windows))]
            SaveError::Io { source, .. } => SaveRecoveryCause::Io(source.kind()),
            SaveError::Backend { .. } => SaveRecoveryCause::Backend,
            SaveError::Aborted => SaveRecoveryCause::Aborted,
            SaveError::QuotaExceeded { .. } => SaveRecoveryCause::QuotaExceeded,
            SaveError::PermissionDenied => SaveRecoveryCause::PermissionDenied,
            SaveError::Conflict { current_revision } => SaveRecoveryCause::Conflict {
                current_revision: *current_revision,
            },
            SaveError::Indeterminate { .. } => SaveRecoveryCause::AwaitingReceipt,
            _ => SaveRecoveryCause::Other,
        }
    }

    pub(crate) fn uncertainty(&self) -> Option<(SaveOperationId, SaveRecoveryCause, String)> {
        match self {
            Self::Indeterminate {
                operation_id,
                last_error,
                ..
            } => Some((*operation_id, self.cause(), last_error.to_string())),
            Self::AwaitingReceipt { operation_id } => Some((
                *operation_id,
                self.cause(),
                SaveError::Indeterminate {
                    operation_id: *operation_id,
                }
                .to_string(),
            )),
            _ => None,
        }
    }

    pub(crate) fn into_result(self) -> Commit {
        match self {
            Self::Committed(receipt) => Ok(receipt),
            Self::DefinitivelyRejected(error) => Err(error),
            Self::AwaitingReceipt { operation_id } => {
                Err(SaveError::Indeterminate { operation_id })
            }
            Self::Indeterminate {
                operation_id,
                last_error,
                ..
            } => match last_error {
                SaveError::QuotaExceeded { .. }
                | SaveError::PermissionDenied
                | SaveError::Conflict { .. } => Err(SaveError::Indeterminate { operation_id }),
                error => Err(error),
            },
        }
    }
}

/// Transport selection is independent of the receipt protocol.
pub(crate) struct CommitIo<'a, B> {
    backend: &'a B,
    #[cfg(any(unix, windows))]
    direct: bool,
}

impl<'a, B: SaveBackend> CommitIo<'a, B> {
    pub(crate) fn new(backend: &'a B, direct: bool) -> Self {
        #[cfg(not(any(unix, windows)))]
        debug_assert!(!direct);
        Self {
            backend,
            #[cfg(any(unix, windows))]
            direct,
        }
    }

    pub(crate) async fn load(
        &self,
        key: &SaveSlotKey,
    ) -> Result<Option<LoadedSaveSlot>, SaveError> {
        #[cfg(any(unix, windows))]
        if self.direct {
            return self.backend.load_slot_blocking(key);
        }
        self.backend.load_slot(key).await
    }

    async fn inspect(
        &self,
        key: &SaveSlotKey,
        id: SaveOperationId,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        #[cfg(any(unix, windows))]
        if self.direct {
            return self.backend.inspect_operation_blocking(key, id);
        }
        self.backend.inspect_operation(key, id).await
    }

    pub(crate) async fn commit(&self, request: &SaveCommitRequest) -> Commit {
        #[cfg(any(unix, windows))]
        if self.direct {
            return self.backend.commit_blocking(request.clone());
        }
        self.backend.commit(request.clone()).await
    }

    pub(crate) async fn fresh(
        &self,
        request: &mut SaveCommitRequest,
        mut next: impl FnMut(&B) -> Result<SaveOperationId, SaveError>,
        retry_abort: bool,
    ) -> Recovery {
        let mut retries = 0;
        loop {
            let mut result = self.commit(request).await;
            if retry_abort && matches!(result, Err(SaveError::Aborted)) {
                result = self.commit(request).await;
            }
            if retries == ID_RETRIES
                || !matches!(result, Err(SaveError::OperationAlreadyCommitted(_)))
            {
                return Recovery::fresh(result);
            }
            retries += 1;
            match next(self.backend) {
                Ok(id) => request.operation_id = id,
                Err(error) => return Recovery::DefinitivelyRejected(error),
            }
        }
    }

    pub(crate) async fn resume(&self, request: &SaveCommitRequest, replay: bool) -> Recovery {
        self.recover(
            &request.key,
            request.expected_revision,
            request.operation_id,
            replay.then_some(request),
        )
        .await
    }

    pub(super) async fn recover(
        &self,
        key: &SaveSlotKey,
        expected: Option<SaveRevision>,
        id: SaveOperationId,
        mut replay: Option<&SaveCommitRequest>,
    ) -> Recovery {
        loop {
            let observation = self.inspect(key, id).await;
            if !matches!(observation, Ok(None)) {
                return Recovery::observe(id, observation, expected, None);
            }
            let current = match self.load(key).await {
                Ok(slot) => slot.map(|slot| slot.revision),
                Err(error) => return Recovery::observe(id, Err(error), expected, None),
            };
            let decision = Recovery::observe(id, Ok(None), expected, current);
            match (&decision, replay.take()) {
                // A publication can race the first inspection. Verify absence again.
                (Recovery::DefinitivelyRejected(_), _) => {
                    return Recovery::observe(id, self.inspect(key, id).await, expected, current);
                }
                (
                    Recovery::Indeterminate {
                        replay_eligible: true,
                        ..
                    },
                    Some(request),
                ) => match self.commit(request).await {
                    Err(SaveError::Conflict { .. } | SaveError::OperationAlreadyCommitted(_)) => {
                        continue;
                    }
                    result => return Recovery::observe(id, result.map(Some), expected, current),
                },
                _ => return decision,
            }
        }
    }
}
