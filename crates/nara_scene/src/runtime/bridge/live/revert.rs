use super::*;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRevertResult {
    pub stamp: LiveSampleStamp,
    pub reverted_fields: u32,
    pub field_versions: Vec<(LiveEntityAddress, ComponentTypeId, ComponentFieldPath, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FieldRevertError {
    #[error("field_revert requires a paused session")]
    NotPaused,
    #[error("the revert request belongs to another live session")]
    SessionMismatch,
    #[error("the fixed tick advanced from {expected} to {actual}; use a disposable session")]
    TickAdvanced { expected: u64, actual: u64 },
    #[error("the {0:?} fence does not match the current sample")]
    FenceMismatch(FenceCheck),
    #[error("the target write operation was not found in the revert journal")]
    OperationNotFound,
    /// The operation is recorded or past the caller watermark, but has no available inverse.
    #[error("the operation has no available inverse or expired from the 256-entry revert journal")]
    Expired,
    #[error(
        "undo unavailable because the complete inverse could not be retained within the journal budget"
    )]
    UndoUnavailable,
    #[error("the target write operation was already reverted")]
    AlreadyReverted,
    #[error("a field value changed since the target write")]
    ValueDrifted,
    #[error("a field version changed since the target write")]
    VersionDrifted,
    #[error("the target entity is no longer live")]
    EntityNotLive,
    #[error("the target component is no longer present")]
    MissingComponent,
    #[error("reverting the field write failed: {0}")]
    WriteFailed(#[from] LiveWriteError),
}

/// Safely reverts a recorded live field write only while paused at the exact same fixed tick
/// and with matching field values and versions.
pub fn revert_live_bridge_operation(
    world: &mut World,
    stamp: LiveSampleStamp,
    paused: bool,
    key: OperationKey,
    target_operation: OperationKey,
    fence: LiveFence,
) -> Result<FieldRevertResult, FieldRevertError> {
    if !paused {
        return Err(FieldRevertError::NotPaused);
    }
    use FieldRevertError::*;
    if key.session_epoch != stamp.session_epoch
        || target_operation.session_epoch != stamp.session_epoch
        || LiveSession::current(world).is_none_or(|session| session.epoch != stamp.session_epoch)
    {
        return Err(SessionMismatch);
    }
    fence.check(stamp).map_err(|error| match error {
        LiveWriteError::FenceMismatch(check) => FenceMismatch(check),
        error => WriteFailed(error),
    })?;
    world.resource_scope(|world, mut live: nara_ecs::Mut<LiveSession>| {
        let index = live
            .journal
            .iter()
            .position(|entry| entry.operation == target_operation)
            .ok_or_else(|| match live.lookup(target_operation) {
                OperationStatus::Recorded { .. } => Expired,
                OperationStatus::NotFoundOrExpired
                    if target_operation.op_id != 0
                        && live.callers.iter().any(|&(caller, last)| {
                            caller == target_operation.caller_id && last >= target_operation.op_id
                        }) =>
                {
                    Expired
                }
                _ => OperationNotFound,
            })?;
        let record = &live.journal[index];
        if record.reverted {
            return Err(AlreadyReverted);
        }
        if record.write_tick != stamp.fixed_tick {
            return Err(TickAdvanced {
                expected: record.write_tick,
                actual: stamp.fixed_tick,
            });
        }
        let caps = world
            .get_resource::<RuntimeCapabilities>()
            .cloned()
            .unwrap_or_default();
        let undo = record
            .undo
            .as_ref()
            .ok_or(FieldRevertError::UndoUnavailable)?;
        for field in &record.fields {
            if resolve(world, field.key.target).ok() != Some(field.entity) {
                return Err(EntityNotLive);
            }
            if field.post_field_version == u64::MAX
                || field.key.version(world) != field.post_field_version
            {
                return Err(VersionDrifted);
            }
        }
        if !undo
            .matches_current(&caps, world)
            .map_err(|error| match error {
                UnknownComponent(_) => WriteFailed(LiveWriteError::Unauthorized),
                nara_reflect::RuntimeAccessError::MissingComponent(_) => {
                    FieldRevertError::MissingComponent
                }
                _ => WriteFailed(RuntimeBridgeError::Access(error).into()),
            })?
        {
            return Err(ValueDrifted);
        }
        let caller = live
            .reserve(key)
            .map_err(|_| WriteFailed(LiveWriteError::RuntimeRejected))?;
        live.journal[index]
            .undo
            .as_ref()
            .expect("validated inverse")
            .replay_with_budget(&caps, world, 0)
            .map_err(|e| WriteFailed(transaction_failure(e).error))?;
        for field in &live.journal[index].fields {
            let key = &field.key;
            record_field_write(world, key.target, key.component.clone(), key.path.clone());
        }
        let record = &mut live.journal[index];
        record.reverted = true;
        let reverted_fields = record.fields.len() as u32;
        let field_versions = record
            .fields
            .iter()
            .map(|field| {
                let key = &field.key;
                (
                    key.target,
                    key.component.clone(),
                    key.path.clone(),
                    key.version(world),
                )
            })
            .collect();
        live.record_receipt(
            caller,
            ReliableWriteReceipt {
                key,
                stamp,
                committed_prefix: reverted_fields,
                failed_op: None,
                unattempted_suffix: 0,
            },
        );
        Ok(FieldRevertResult {
            stamp,
            reverted_fields,
            field_versions,
        })
    })
}
