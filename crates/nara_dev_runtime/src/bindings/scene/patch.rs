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
    versions: BTreeMap<(Entity, String, String), u64>,
    epoch: u64,
}
struct Entry {
    key: OperationKey,
    reverted: bool,
    request: PatchOp,
}
impl Journal {
    fn entry(&self, k: PatchOperationKey) -> Option<&Entry> {
        self.entries.iter().find(|e| {
            e.key.session_epoch == k.session_epoch
                && e.key.caller_id == k.caller_id
                && e.key.op_id == k.op_id
        })
    }
}
pub(super) fn version(w: &World, e: Entity, id: &str, path: &str) -> u64 {
    w.get_resource::<Journal>()
        .and_then(|j| j.versions.get(&(e, id.into(), path.into())))
        .copied()
        .unwrap_or(0)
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
        request_digest: k.request_digest.unwrap_or(digest),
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
    let s = LiveSampleStamp {
        session_epoch: stamp.session_epoch,
        control_gen: stamp.control_gen,
        fixed_tick: stamp.fixed_tick,
        sample_phase: phase(stamp.sample_phase.unwrap_or(SessionSamplePhase::PostFixed)),
    };
    let k = match *op {
        PatchOp::FieldWrite { key, .. }
        | PatchOp::FieldRevert { key, .. }
        | PatchOp::LookupOp { key } => key,
    };
    if k.session_epoch != s.session_epoch {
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
    if let Some(entry) = w.resource::<Journal>().entry(k) {
        if !matches!(op, PatchOp::LookupOp { .. }) && entry.request != *op {
            r.status = Status::DigestMismatch;
            return Err("operation ID already used with another payload".into());
        }
        let lookup = key(k, entry.key.request_digest);
        return lookup_status(w, s, lookup, r);
    }
    let payload = match op {
        PatchOp::LookupOp { .. } => return lookup_status(w, s, key(k, [0; 32]), r),
        PatchOp::FieldWrite {
            fence: f,
            expected_revision,
            atomicity,
            edits,
            ..
        } => {
            let mut operations = vec![];
            for edit in edits {
                let target = resolve(w, edit)?;
                let component = component_id(&edit.component)?;
                let path = field(&edit.path)?;
                let (before, _) = read(w, s, target, &component, &path)?;
                let hint = Some(before.kind());
                operations.push(FencedWrite {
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
                });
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
            let stored_target = w.resource::<Journal>().entry(*t).map(|e| e.key);
            if let Some(entry_key) = stored_target
                && t.request_digest
                    .is_some_and(|d| d != entry_key.request_digest)
            {
                r.status = Status::DigestMismatch;
                return Err("target operation digest mismatch".into());
            }
            let target = OperationKey {
                session_epoch: t.session_epoch,
                caller_id: t.caller_id,
                op_id: t.op_id,
                request_digest: t
                    .request_digest
                    .or_else(|| stored_target.map(|e| e.request_digest))
                    .unwrap_or([0; 32]),
            };
            let revert_digest = op.digest().map_err(|e| e.to_string())?;
            if k.request_digest.is_some_and(|d| d != revert_digest) {
                r.status = Status::DigestMismatch;
                return Err("digest mismatch".into());
            }
            let revert_key = key(k, revert_digest);
            match revert_live_bridge_operation(w, s, stamp.paused, revert_key, target, fence(*f)) {
                Ok(result) => {
                    r.status = Status::Reverted;
                    r.committed_prefix = result.reverted_fields;
                    for (addr, component, path, field_version) in result.field_versions {
                        record_field_versions(w, s, addr, &component, &path, field_version);
                        r.field_versions.push(FieldVersionEntry {
                            entity: addr.entity.to_string(),
                            component: component.to_string(),
                            path: path.to_string(),
                            field_version,
                        });
                    }
                    let mut journal = w.resource_mut::<Journal>();
                    for e in &mut journal.entries {
                        if e.key.session_epoch == t.session_epoch
                            && e.key.caller_id == t.caller_id
                            && e.key.op_id == t.op_id
                        {
                            e.reverted = true;
                        }
                    }
                    journal.entries.push_back(Entry {
                        key: revert_key,
                        reverted: true,
                        request: op.clone(),
                    });
                    if journal.entries.len() > 256 {
                        journal.entries.pop_front();
                    }
                    return Ok(());
                }
                Err(FieldRevertError::SessionMismatch) => {
                    r.status = Status::SessionMismatch;
                    return Err(FieldRevertError::SessionMismatch.to_string());
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    };
    let key = key(k, payload.digest().map_err(|e| e.to_string())?);
    let request = LiveBridgeRequest::ReliableWrite(ReliableWriteBatch {
        key,
        payload: payload.clone(),
    });
    // The observed JSON endpoint distinguishes cached replies from fresh mutations.
    let bytes = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    let (bytes, changed) =
        execute_live_bridge_json_observed(w, s, &bytes).map_err(|e| e.to_string())?;
    let reply: Reply = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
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
    if !changed && receipt.committed_prefix > 0 {
        return lookup_status(w, s, key, r);
    }
    r.committed_prefix = receipt.committed_prefix;
    if let Some(failure) = receipt.failed_op {
        r.failed_index = Some(failure.index);
        r.error = Some(failure.error.to_string())
    } else if let PatchOp::FieldRevert {
        target_operation: t,
        ..
    } = op
    {
        r.status = Status::Reverted;
        for e in &mut w.resource_mut::<Journal>().entries {
            if e.key.caller_id == t.caller_id && e.key.op_id == t.op_id {
                e.reverted = true
            }
        }
    } else {
        r.status = Status::Applied
    }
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
        record_field_versions(w, s, target, &component, &path, field_version);
        r.field_versions.push(FieldVersionEntry {
            entity: target.entity.to_string(),
            component: component.to_string(),
            path: path.to_string(),
            field_version,
        });
    }
    let mut journal = w.resource_mut::<Journal>();
    journal.entries.push_back(Entry {
        key,
        reverted: false,
        request: op.clone(),
    });
    if journal.entries.len() > 256 {
        journal.entries.pop_front();
    }
    Ok(())
}

fn record_field_versions(
    w: &mut World,
    s: LiveSampleStamp,
    target: LiveEntityAddress,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    field_version: u64,
) {
    if let Some(e) = w.resource::<SceneManager>().resolve_live_entity(w, target) {
        let mut prefix = path.segments().to_vec();
        loop {
            let parent = ComponentFieldPath::new(prefix.clone());
            let version = if parent == *path {
                field_version
            } else {
                read(w, s, target, component, &parent).map_or(field_version, |(_, v)| v)
            };
            w.resource_mut::<Journal>()
                .versions
                .insert((e, component.to_string(), parent.to_string()), version);
            if prefix.pop().is_none() {
                break;
            }
        }
    }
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
