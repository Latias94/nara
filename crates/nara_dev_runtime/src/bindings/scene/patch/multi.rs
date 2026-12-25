use super::*;
use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance};
use nara_scene::SceneInstanceId;

pub(super) struct Receipt {
    pub reverted: bool,
    pub version: FieldVersionEntry,
    pub tick: u64,
    pub undo: Option<(MultiMeshInstanceAddress, Entity, MultiMesh3dInstance)>,
}

pub(super) fn apply(
    w: &mut World,
    r: &mut PatchResponse,
    key: OperationKey,
    target: &MultiMeshInstanceAddress,
    revert: Option<(Entity, OperationKey)>,
    edit: impl FnOnce(&mut MultiMesh3dInstance) -> Result<(), String>,
) -> Result<(), String> {
    let address = LiveEntityAddress {
        instance: SceneInstanceId::from_raw(target.scene_instance),
        entity: target
            .entity_uuid
            .parse()
            .map_err(|_| "invalid entity UUID")?,
    };
    let e = w
        .get_resource::<SceneManager>()
        .and_then(|m| m.resolve_live_entity(w, address))
        .filter(|&e| revert.is_none_or(|(old, _)| old == e))
        .ok_or("instance owner is not live")?;
    let mut mesh = w
        .get_mut::<MultiMesh3d>(e)
        .ok_or("entity has no MultiMesh3d")?;
    let actual = mesh.instances.revision();
    if target.instance_revision != actual {
        r.status = Status::StaleRevision;
        return Err(format!(
            "stale instance revision: expected {}, actual {actual}",
            target.instance_revision
        ));
    }
    let index = target.instance_index as usize;
    let before = *mesh
        .instances
        .as_slice()
        .get(index)
        .ok_or("instance index out of range")?;
    let mut next = before;
    edit(&mut next)?;
    mesh.instances
        .edit_batch(|batch| batch.set_instance(index, next))
        .map_err(|e| e.to_string())?;
    let field_version = mesh.instances.revision();
    let version = FieldVersionEntry {
        scene_instance: Some(target.scene_instance),
        entity: address.entity.to_string(),
        component: "nara.MultiMesh3d".into(),
        path: format!("instances[{index}]"),
        field_version,
    };
    r.status = if let Some((_, original)) = revert {
        // Consume only after a successful edit, even when the revision did not change.
        if let Some(receipt) = w
            .resource_mut::<Journal>()
            .entries
            .iter_mut()
            .find(|entry| entry.key == original)
            .and_then(|entry| entry.multi.as_mut())
        {
            receipt.reverted = true;
            receipt.undo = None;
        }
        Status::Reverted
    } else {
        Status::Applied
    };
    r.committed_prefix = 1;
    r.field_versions.push(version.clone());
    // A later edit to any slot invalidates the undo address.
    let undo = revert.is_none().then(|| {
        (
            MultiMeshInstanceAddress {
                instance_revision: field_version,
                ..target.clone()
            },
            e,
            before,
        )
    });
    record(
        w,
        Entry {
            key,
            public_digest: key.request_digest,
            prefix_failure: None,
            multi: Some(Box::new(Receipt {
                reverted: false,
                version,
                tick: r.stamp.fixed_tick,
                undo,
            })),
        },
    );
    Ok(())
}
