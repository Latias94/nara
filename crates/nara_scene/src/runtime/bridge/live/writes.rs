use super::*;
pub(super) fn transaction_failure(failure: RuntimeTransactionError) -> FailedWrite {
    FailedWrite {
        index: failure.index as u32,
        error: RuntimeBridgeError::Access(failure.error).into(),
    }
}

fn commit_fields(
    world: &mut World,
    operations: Vec<FencedWrite>,
    journal: &mut JournalEntry,
) -> Result<bool, FailedWrite> {
    let caps = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    let mut writes = Vec::with_capacity(operations.len());

    for (index, write) in operations.into_iter().enumerate() {
        let failure = |error| FailedWrite {
            index: index as u32,
            error,
        };
        let RuntimeOp::WriteField {
            target,
            component,
            path,
            value,
        } = write.operation
        else {
            return Err(failure(LiveWriteError::UnsupportedOperation));
        };
        let entity = resolve(world, target).map_err(|e| failure(e.into()))?;
        let key = FieldVersionKey {
            target,
            component,
            path,
        };
        key.check(
            world,
            write.expected_field_version,
            write.expected_value.as_ref(),
        )
        .map_err(failure)?;
        writes.push((entity, key, value));
    }
    let mut tx = caps
        .begin_transaction(world)
        .with_undo_budget(journal.remaining());
    let mut changed = false;
    let mut keys = Vec::with_capacity(writes.len());
    for (entity, key, value) in writes {
        changed |= tx
            .write_field(entity, &key.component, &key.path, value)
            .map_err(transaction_failure)?;
        keys.push((entity, key));
    }
    let undo = tx.commit().map_err(transaction_failure)?;
    for (entity, key) in keys {
        record_field_write(world, key.target, key.component.clone(), key.path.clone());
        if !journal.incomplete && !journal.unavailable && journal.seen.insert(key.clone()) {
            journal.field_bytes = journal
                .field_bytes
                .saturating_add(size_of::<RevertField>())
                .saturating_add(key.component.as_str().len())
                .saturating_add(key.path.retained_bytes() - size_of::<ComponentFieldPath>());
            journal.fields.push(RevertField {
                key,
                entity,
                post_field_version: 0,
            });
        }
    }
    journal.committed(world, &caps, undo);
    Ok(changed)
}

pub(super) fn write_batch(
    world: &mut World,
    live: &mut LiveSession,
    limits: RuntimeBridgeLimits,
    stamp: LiveSampleStamp,
    batch: ReliableWriteBatch,
) -> Result<(ReliableWriteReceipt, WriteEffect), LiveBridgeError> {
    let ReliableWriteBatch { key, payload } = batch;
    if key.session_epoch != live.epoch {
        return Err(LiveBridgeError::SessionMismatch);
    }
    if payload.digest()? != key.request_digest {
        return Err(LiveBridgeError::DigestMismatch);
    }
    match live.lookup(key) {
        OperationStatus::Recorded { receipt } => return Ok((receipt, WriteEffect::Replayed)),
        OperationStatus::DigestMismatch => return Err(LiveBridgeError::DigestMismatch),
        _ => {}
    }
    let count = payload.operations.len();
    if count == 0 || count > (limits.max_batch_ops as usize).min(wire::MAX_WIRE_OPERATIONS) {
        return Err(LiveBridgeError::InvalidBatchLength);
    }
    let caller = live.reserve(key)?;
    let mut receipt = ReliableWriteReceipt {
        key,
        stamp,
        committed_prefix: 0,
        failed_op: None,
        unattempted_suffix: 0,
    };
    let check = |world: &World| {
        payload.fence.check(stamp)?;
        if payload
            .expected_revision
            .is_some_and(|expected| expected != revision(world))
        {
            return Err(LiveWriteError::StaleRevision);
        }
        Ok(())
    };
    let mut mutated = false;
    let mut entry = JournalEntry::default();
    match payload.atomicity {
        LiveWriteAtomicity::Batch => {
            for (index, write) in payload.operations.into_iter().enumerate() {
                let result = check(world).and_then(|()| {
                    if matches!(write.operation, RuntimeOp::WriteField { .. }) {
                        commit_fields(world, vec![write], &mut entry)
                            .map_err(|failure| failure.error)
                    } else {
                        let changed = apply_write(world, limits, write)?;
                        entry = JournalEntry {
                            incomplete: true,
                            ..Default::default()
                        };
                        Ok(changed)
                    }
                });
                match result {
                    Ok(changed) => mutated |= changed,
                    Err(error) => {
                        receipt.failed_op = Some(FailedWrite {
                            index: index as u32,
                            error,
                        });
                        break;
                    }
                }
                receipt.committed_prefix += 1;
            }
        }
        LiveWriteAtomicity::AllOrNothing => {
            match check(world)
                .map_err(|error| FailedWrite { index: 0, error })
                .and_then(|()| commit_fields(world, payload.operations, &mut entry))
            {
                Ok(changed) => {
                    mutated = changed;
                    receipt.committed_prefix = count as u32;
                }
                Err(failure) => receipt.failed_op = Some(failure),
            }
        }
    }
    if let Some(failure) = receipt.failed_op {
        receipt.unattempted_suffix = count as u32 - failure.index - 1;
    }
    // Capture the final committed prefix once, including overlapping parent/child writes.
    for field in &mut entry.fields {
        field.post_field_version = field.key.version(world);
    }
    let bytes = entry.bytes();
    if !entry.incomplete && (entry.unavailable || !entry.fields.is_empty()) {
        while live.journal.len() == JOURNAL_CAPACITY || live.journal_bytes + bytes > JOURNAL_BYTES {
            live.journal_bytes -= live.journal.pop_front().expect("journal occupancy").bytes;
        }
        live.journal_bytes += bytes;
        live.journal.push_back(RevertRecord {
            operation: key,
            write_tick: stamp.fixed_tick,
            fields: entry.fields,
            reverted: false,
            bytes,
            undo: entry.undo,
        });
    }
    live.record_receipt(caller, receipt);
    Ok((
        receipt,
        if mutated {
            WriteEffect::Mutated
        } else {
            WriteEffect::Unchanged
        },
    ))
}

impl LiveSession {
    pub(super) fn record_receipt(&mut self, caller: usize, receipt: ReliableWriteReceipt) {
        if self.capacity > 0 {
            while self.receipts.len() >= self.capacity {
                self.receipts.pop_front();
            }
            self.receipts.push_back(receipt);
        }
        if caller == self.callers.len() {
            self.callers
                .push((receipt.key.caller_id, receipt.key.op_id));
        } else {
            self.callers[caller].1 = receipt.key.op_id;
        }
    }
}

fn apply_write(
    world: &mut World,
    limits: RuntimeBridgeLimits,
    write: FencedWrite,
) -> Result<bool, LiveWriteError> {
    match &write.operation {
        RuntimeOp::InsertComponent { .. }
        | RuntimeOp::RemoveComponent { .. }
        | RuntimeOp::WriteTransformsXy { .. }
        | RuntimeOp::WriteTransforms { .. } => {
            if write.expected_value.is_some() || write.expected_field_version.is_some() {
                return Err(LiveWriteError::InvalidPrecondition);
            }
        }
        _ => return Err(LiveWriteError::UnsupportedOperation),
    }
    let capabilities = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    match write.operation {
        RuntimeOp::WriteTransformsXy { targets, values } => {
            return Ok(super::super::transforms::write(
                super::super::transforms::PackedTransform::Xy,
                world,
                &capabilities,
                limits,
                &targets,
                &values,
                || Ok(()),
            )?);
        }
        RuntimeOp::WriteTransforms { targets, values } => {
            return Ok(super::super::transforms::write(
                super::super::transforms::PackedTransform::Trs,
                world,
                &capabilities,
                limits,
                &targets,
                &values,
                || Ok(()),
            )?);
        }
        _ => {}
    }
    let mut budget = ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
    let result = execute_operation(
        world,
        limits,
        write.operation,
        &mut budget,
        None,
        &mut |_| true,
    )?;
    Ok(match result {
        RuntimeOpResult::Removed(removed) => removed,
        _ => true,
    })
}
