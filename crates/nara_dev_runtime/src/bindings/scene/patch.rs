use super::*;
use LiveBridgeResponse as Reply;
use PatchOutcomeStatus as Status;
use nara_scene::{
    LiveEntityAddress,
    bridge::{RuntimeBridgeSession, RuntimeOp, live::*},
};

#[derive(Default, Resource)]
struct Journal {
    entries: VecDeque<Entry>,
    // Match the live bridge caller budget. Eviction only drops receipts, never watermarks.
    callers: std::collections::BTreeMap<u64, u64>,
    epoch: u64,
}
#[cfg(feature = "render-data-3d")]
mod multi;
struct Entry {
    #[cfg(feature = "render-data-3d")]
    multi: Option<Box<multi::Receipt>>,
    key: OperationKey,
    public_digest: [u8; 32],
    // A Batch may have a valid bridge prefix followed by a local resolution error.
    prefix_failure: Option<(u32, String)>,
}
impl Journal {
    fn expired(&self, k: PatchOperationKey) -> bool {
        k.op_id != 0
            && self
                .callers
                .get(&k.caller_id)
                .is_some_and(|&last| k.op_id <= last)
    }
    fn entry(&self, k: PatchOperationKey) -> Option<&Entry> {
        self.entries.iter().find(|e| {
            e.key.session_epoch == k.session_epoch
                && e.key.caller_id == k.caller_id
                && e.key.op_id == k.op_id
        })
    }
}
fn live_stamp(stamp: SessionSampleStamp) -> LiveSampleStamp {
    LiveSampleStamp {
        session_epoch: stamp.session_epoch,
        control_gen: stamp.control_gen,
        fixed_tick: stamp.fixed_tick,
        sample_phase: phase(stamp.sample_phase.unwrap_or(SessionSamplePhase::PostFixed)),
    }
}
pub(super) fn version(w: &World, e: Entity, component: &ComponentTypeId, path: &str) -> u64 {
    let Some(address) = w
        .get_resource::<SceneManager>()
        .and_then(|m| m.address_of(w, e))
    else {
        return 0;
    };
    let Ok(path) = field(path) else { return 0 };
    live_field_version(w, address, component, &path)
}
fn phase(p: SessionSamplePhase) -> SamplePhase {
    match p {
        SessionSamplePhase::Paused => SamplePhase::Paused,
        SessionSamplePhase::PreFixed => SamplePhase::PreFixed,
        SessionSamplePhase::PostFixed => SamplePhase::PostFixed,
        SessionSamplePhase::PostPresent => SamplePhase::PostPresent,
    }
}
fn fence(f: SessionFence) -> LiveFence {
    LiveFence {
        session_epoch: f.session_epoch,
        control_gen: f.control_gen,
        fixed_tick: f.fixed_tick,
        sample_phase: f.sample_phase.map(phase),
    }
}
fn key(k: PatchOperationKey, digest: [u8; 32]) -> OperationKey {
    OperationKey {
        session_epoch: k.session_epoch,
        caller_id: k.caller_id,
        op_id: k.op_id,
        request_digest: digest,
    }
}
fn read(
    w: &mut World,
    s: LiveSampleStamp,
    target: LiveEntityAddress,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> Result<(Cv, u64), String> {
    match execute_live_bridge(
        w,
        s,
        LiveBridgeRequest::ReadField {
            session_epoch: s.session_epoch,
            target,
            component: component.clone(),
            path: path.clone(),
        },
    ) {
        Reply::Field {
            value,
            field_version,
            ..
        } => Ok((value, field_version)),
        other => Err(format!("{other:?}")),
    }
}
fn resolve(w: &World, edit: &PatchFieldEdit) -> Result<LiveEntityAddress, String> {
    let manager = w
        .get_resource::<SceneManager>()
        .ok_or("no live scene manager")?;
    let mut matches = manager
        .ready_instances()
        .filter(|(i, _)| edit.scene_instance.is_none_or(|id| id == i.raw()))
        .flat_map(|(instance, _)| {
            manager
                .entities(instance)
                .into_iter()
                .flatten()
                .map(move |(&entity, &e)| (LiveEntityAddress { instance, entity }, e))
        })
        .filter(|(a, e)| {
            a.entity.to_string() == edit.entity
                || w.get::<Name>(*e).is_some_and(|n| n.as_str() == edit.entity)
        });
    let (address, _) = matches.next().ok_or("entity is not live")?;
    if matches.next().is_some() {
        return Err("ambiguous live address".into());
    }
    Ok(address)
}
pub(super) fn apply(w: &mut World, q: &PatchRequest, stamp: SessionSampleStamp) -> PatchResponse {
    let mut r = PatchResponse {
        stamp,
        status: Status::Rejected,
        committed_prefix: 0,
        failed_index: None,
        error: None,
        field_versions: vec![],
    };
    if let Err(e) = execute(w, &q.op, &mut r) {
        r.error = Some(e)
    }
    r
}
fn execute(w: &mut World, op: &PatchOp, r: &mut PatchResponse) -> Result<(), String> {
    let stamp = r.stamp;
    let s = live_stamp(stamp);
    let k = match *op {
        PatchOp::FieldWrite { key, .. }
        | PatchOp::MultiMeshWrite { key, .. }
        | PatchOp::FieldRevert { key, .. }
        | PatchOp::LookupOp { key } => key,
    };
    if k.session_epoch != s.session_epoch
        || matches!(op, PatchOp::MultiMeshWrite { target, .. } if target.session_epoch != s.session_epoch)
    {
        r.status = Status::SessionMismatch;
        return Err("session mismatch".into());
    }
    RuntimeBridgeSession::open_live(w, s.session_epoch, Default::default(), Default::default())
        .map_err(|e| e.to_string())?;
    if w.get_resource::<Journal>()
        .is_none_or(|j| j.epoch != s.session_epoch)
    {
        w.insert_resource(Journal {
            epoch: s.session_epoch,
            ..Default::default()
        });
    }
    let public_digest = op.digest().map_err(|e| e.to_string())?;
    let lookup = matches!(op, PatchOp::LookupOp { .. });
    if !lookup && k.request_digest.is_some_and(|d| d != public_digest) {
        r.status = Status::DigestMismatch;
        return Err("digest mismatch".into());
    }
    if let Some(entry) = w.resource::<Journal>().entry(k) {
        if k.request_digest.is_some_and(|d| d != entry.public_digest)
            || (!lookup && entry.public_digest != public_digest)
        {
            r.status = Status::DigestMismatch;
            return Err("operation ID already used with another payload".into());
        }
        #[cfg(feature = "render-data-3d")]
        if let Some(receipt) = &entry.multi {
            r.status = Status::Recorded;
            r.committed_prefix = 1;
            r.field_versions.push(receipt.version.clone());
            return Ok(());
        }
        let failure = entry.prefix_failure.clone();
        lookup_status(w, s, entry.key, r)?;
        if r.status == Status::Recorded
            && let Some((index, error)) = failure
        {
            r.failed_index = Some(index);
            r.error = Some(error);
        }
        return Ok(());
    }
    let journal = w.resource::<Journal>();
    if !lookup {
        if k.op_id == 0 || journal.expired(k) {
            r.status = Status::NotFoundOrExpired;
            return Err(LiveBridgeError::NotFoundOrExpired.to_string());
        }
        if journal.callers.len() >= 64 && !journal.callers.contains_key(&k.caller_id) {
            return Err(LiveBridgeError::ReceiptBudgetExhausted.to_string());
        }
    }
    let mut prefix_failure = None;
    let payload = match op {
        PatchOp::LookupOp { .. } => {
            r.status = Status::NotFoundOrExpired;
            return Ok(());
        }
        #[cfg(feature = "render-data-3d")]
        PatchOp::MultiMeshWrite {
            target,
            fence,
            transform,
            color,
            custom,
            ..
        } => {
            fence.matches(stamp)?;
            return multi::apply(w, r, key(k, public_digest), target, None, |next| {
                use nara_core::{Affine3A, Mat4, Vec4};
                if transform.is_none() && color.is_none() && custom.is_none() {
                    return Err("empty instance edit".into());
                }
                if let Some(cols) = transform {
                    let m = Mat4::from_cols_array(cols);
                    if !m.is_finite() || m.row(3) != Vec4::W {
                        return Err("expected a finite affine transform".into());
                    }
                    next.transform = Affine3A::from_mat4(m);
                }
                if let Some(v) = color {
                    next.color = Vec4::from_array(*v);
                }
                if let Some(v) = custom {
                    next.custom = Vec4::from_array(*v);
                }
                Ok(())
            });
        }
        #[cfg(not(feature = "render-data-3d"))]
        PatchOp::MultiMeshWrite { .. } => return Err("MultiMesh3d requires render-data-3d".into()),
        PatchOp::FieldWrite {
            fence: f,
            expected_revision,
            atomicity,
            edits,
            ..
        } => {
            let mut operations = vec![];
            for (index, edit) in edits.iter().enumerate() {
                match prepare(w, s, edit) {
                    Ok(write) => operations.push(write),
                    Err(error) if *atomicity == PatchAtomicity::Batch && index > 0 => {
                        prefix_failure = Some((index as u32, error));
                        break;
                    }
                    Err(error) => {
                        r.failed_index = Some(index as u32);
                        return Err(error);
                    }
                }
            }
            ReliableWritePayload {
                fence: fence(*f),
                expected_revision: *expected_revision,
                operations,
                atomicity: match atomicity {
                    PatchAtomicity::Batch => LiveWriteAtomicity::Batch,
                    PatchAtomicity::AllOrNothing => LiveWriteAtomicity::AllOrNothing,
                },
            }
        }
        PatchOp::FieldRevert {
            target_operation: t,
            fence: f,
            ..
        } => {
            if t.session_epoch != s.session_epoch {
                r.status = Status::SessionMismatch;
                return Err("target session mismatch".into());
            }
            let Some(entry) = journal.entry(*t) else {
                if journal.expired(*t) {
                    r.status = Status::Expired;
                    return Err(FieldRevertError::Expired.to_string());
                }
                r.status = Status::NotFoundOrExpired;
                return Err("target operation not found or expired".into());
            };
            if t.request_digest.is_some_and(|d| d != entry.public_digest) {
                r.status = Status::DigestMismatch;
                return Err("target operation digest mismatch".into());
            }
            #[cfg(feature = "render-data-3d")]
            if let Some(receipt) = &entry.multi {
                f.matches(stamp)?;
                if receipt.reverted {
                    r.status = Status::AlreadyReverted;
                    return Err(FieldRevertError::AlreadyReverted.to_string());
                }
                if !stamp.paused || stamp.fixed_tick != receipt.tick {
                    return Err("instance revert requires pause at the original tick".into());
                }
                let (target, owner, before) =
                    receipt.undo.clone().ok_or("cannot revert a revert")?;
                return multi::apply(
                    w,
                    r,
                    key(k, public_digest),
                    &target,
                    Some((owner, entry.key)),
                    |v| {
                        *v = before;
                        Ok(())
                    },
                );
            }
            let target = entry.key;
            let revert_key = key(k, public_digest);
            match revert_live_bridge_operation(w, s, stamp.paused, revert_key, target, fence(*f)) {
                Ok(result) => {
                    r.status = Status::Reverted;
                    r.committed_prefix = result.reverted_fields;
                    for (addr, component, path, field_version) in result.field_versions {
                        r.field_versions.push(FieldVersionEntry {
                            scene_instance: Some(addr.instance.raw()),
                            entity: addr.entity.to_string(),
                            component: component.to_string(),
                            path: path.to_string(),
                            field_version,
                        });
                    }
                    record(
                        w,
                        Entry {
                            #[cfg(feature = "render-data-3d")]
                            multi: None,
                            key: revert_key,
                            public_digest,
                            prefix_failure: None,
                        },
                    );
                    return Ok(());
                }
                Err(FieldRevertError::SessionMismatch) => {
                    r.status = Status::SessionMismatch;
                    return Err(FieldRevertError::SessionMismatch.to_string());
                }
                Err(e @ FieldRevertError::AlreadyReverted) => {
                    r.status = Status::AlreadyReverted;
                    return Err(e.to_string());
                }
                Err(e @ FieldRevertError::Expired) => {
                    r.status = Status::Expired;
                    return Err(e.to_string());
                }
                Err(e @ FieldRevertError::OperationNotFound) => {
                    r.status = Status::NotFoundOrExpired;
                    return Err(e.to_string());
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    };
    let key = key(k, payload.digest().map_err(|e| e.to_string())?);
    lookup_status(w, s, key, r)?;
    if r.status != Status::NotFoundOrExpired {
        return Ok(());
    }
    r.status = Status::Rejected;
    let reply = execute_live_bridge(
        w,
        s,
        LiveBridgeRequest::ReliableWrite(ReliableWriteBatch {
            key,
            payload: payload.clone(),
        }),
    );
    let receipt = match reply {
        Reply::Receipt(receipt) => receipt,
        Reply::Error(e) => {
            r.status = match e {
                LiveBridgeError::DigestMismatch => Status::DigestMismatch,
                LiveBridgeError::NotFoundOrExpired => Status::NotFoundOrExpired,
                _ => Status::Rejected,
            };
            return Err(e.to_string());
        }
        other => return Err(format!("{other:?}")),
    };
    r.committed_prefix = receipt.committed_prefix;
    if let Some(failure) = receipt.failed_op {
        r.failed_index = Some(failure.index);
        r.error = Some(failure.error.to_string());
        prefix_failure = None;
    } else if let Some((index, error)) = &prefix_failure {
        r.failed_index = Some(*index);
        r.error = Some(error.clone());
    } else {
        r.status = Status::Applied
    }
    record(
        w,
        Entry {
            #[cfg(feature = "render-data-3d")]
            multi: None,
            key,
            public_digest,
            prefix_failure,
        },
    );
    for write in payload
        .operations
        .into_iter()
        .take(r.committed_prefix as usize)
    {
        let RuntimeOp::WriteField {
            target,
            component,
            path,
            ..
        } = write.operation
        else {
            continue;
        };
        let (_, field_version) = read(w, s, target, &component, &path)?;

        r.field_versions.push(FieldVersionEntry {
            scene_instance: Some(target.instance.raw()),
            entity: target.entity.to_string(),
            component: component.to_string(),
            path: path.to_string(),
            field_version,
        });
    }
    Ok(())
}
fn record(w: &mut World, entry: Entry) {
    let mut journal = w.resource_mut::<Journal>();
    journal.callers.insert(entry.key.caller_id, entry.key.op_id);
    journal.entries.push_back(entry);
    if journal.entries.len() > 256 {
        journal.entries.pop_front();
    }
}
fn prepare(
    w: &mut World,
    s: LiveSampleStamp,
    edit: &PatchFieldEdit,
) -> Result<FencedWrite, String> {
    let target = resolve(w, edit)?;
    let component = component_id(&edit.component)?;
    let path = field(&edit.path)?;
    let (before, _) = read(w, s, target, &component, &path)?;
    let hint = Some(before.kind());
    Ok(FencedWrite {
        operation: RuntimeOp::WriteField {
            target,
            component,
            path,
            value: decode(&edit.value, hint)?,
        },
        expected_value: edit
            .expected_value
            .as_ref()
            .map(|v| decode(v, hint))
            .transpose()?,
        expected_field_version: edit.expected_field_version,
    })
}
fn lookup_status(
    w: &mut World,
    s: LiveSampleStamp,
    key: OperationKey,
    r: &mut PatchResponse,
) -> Result<(), String> {
    r.status = match execute_live_bridge(w, s, LiveBridgeRequest::LookupOperationStatus(key)) {
        Reply::OperationStatus(OperationStatus::Recorded { receipt }) => {
            r.committed_prefix = receipt.committed_prefix;
            r.failed_index = receipt.failed_op.map(|f| f.index);
            r.error = receipt.failed_op.map(|f| f.error.to_string());
            Status::Recorded
        }
        Reply::OperationStatus(OperationStatus::DigestMismatch) => Status::DigestMismatch,
        Reply::OperationStatus(OperationStatus::SessionMismatch) => Status::SessionMismatch,
        Reply::OperationStatus(OperationStatus::NotFoundOrExpired) => Status::NotFoundOrExpired,
        other => return Err(format!("{other:?}")),
    };
    Ok(())
}
