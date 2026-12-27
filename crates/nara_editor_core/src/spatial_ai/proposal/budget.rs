use nara_dev_protocol::editor_ipc::{ProposalOpWire, SubmitProposalWire};
use nara_reflect::ComponentValue;
use nara_scene::authoring::{
    AuthoringSpatialSnapshot, SceneComponent, SceneEntity, SpatialSnapshotEntity,
    SpatialUnresolvedPrefab,
};

use super::{ProposalStatus, SpatialQueryResult};

// Charge for heap capacity as well as payloads. Map entries include a conservative allowance
// for tree nodes, spare slots, and child pointers.
fn vector<T>(values: &Vec<T>) -> usize {
    values.capacity() * size_of::<T>()
}

fn entries<K, V>(count: usize) -> usize {
    count * (64 + 2 * size_of::<(K, V)>())
}

fn strings(values: &Vec<String>) -> usize {
    vector(values) + values.iter().map(String::capacity).sum::<usize>()
}

pub(super) fn proposal_bytes(proposal: &SubmitProposalWire) -> usize {
    use ProposalOpWire as Op;
    let mut bytes = 512
        + 2 * proposal.proposal_id.capacity()
        + proposal.base_scene_rev.capacity()
        + proposal.summary.as_ref().map_or(0, String::capacity)
        + proposal
            .verify_badges
            .as_ref()
            .and_then(|badges| badges.verified_scene_rev.as_ref())
            .map_or(0, String::capacity)
        + vector(&proposal.ops);
    for revisions in [&proposal.expected_entity_revs, &proposal.spatial_read_revs] {
        bytes += entries::<nara_core::EntityUuid, String>(revisions.len());
        bytes += revisions.values().map(String::capacity).sum::<usize>();
    }
    for op in &proposal.ops {
        bytes += match op {
            Op::SetField {
                component,
                field_path,
                value_ron,
                ..
            } => component.capacity() + field_path.capacity() + value_ron.capacity(),
            Op::PatchBitmask {
                component,
                field_path,
                set_bits,
                clear_bits,
                ..
            } => {
                component.capacity() + field_path.capacity() + vector(set_bits) + vector(clear_bits)
            }
            Op::PatchSet {
                component,
                field_path,
                add,
                remove,
                ..
            } => component.capacity() + field_path.capacity() + strings(add) + strings(remove),
            Op::CreateEntity {
                name,
                components_ron,
                ..
            } => {
                name.as_ref().map_or(0, String::capacity)
                    + entries::<String, String>(components_ron.len())
                    + components_ron
                        .iter()
                        .map(|(key, value)| key.capacity() + value.capacity())
                        .sum::<usize>()
            }
            Op::SetTransform { .. } | Op::DeleteEntity { .. } => 0,
        };
    }
    bytes
}

fn snapshot_entity(row: &SpatialSnapshotEntity) -> usize {
    row.entity_rev.capacity()
        + row.name.as_ref().map_or(0, String::capacity)
        + strings(&row.component_types)
        + strings(&row.unresolved)
        + vector(&row.read_dependencies)
}

pub(super) fn cut_bytes(snapshot: &AuthoringSpatialSnapshot, rows: &Vec<SceneEntity>) -> usize {
    512 + snapshot.base_scene_rev.capacity()
        + vector(&snapshot.prefab_chains)
        + snapshot.prefab_chains.iter().map(vector).sum::<usize>()
        + vector(&snapshot.entities)
        + vector(&snapshot.unresolved_prefabs)
        + vector(rows)
        + snapshot.entities.iter().map(snapshot_entity).sum::<usize>()
        + snapshot
            .unresolved_prefabs
            .iter()
            .map(|entry| match entry {
                SpatialUnresolvedPrefab::DeferredOverride {
                    component, address, ..
                } => component.as_str().len() + address.capacity(),
                SpatialUnresolvedPrefab::UnexpandedInstance { .. } => 0,
            })
            .sum::<usize>()
        + rows.iter().map(row_bytes).sum::<usize>()
}

fn raw_keyed_list_patch_bytes(patch: &nara_scene::authoring::RawKeyedListPatch) -> usize {
    let key_bytes = |k: &nara_reflect::ComponentPropertyKey| match k {
        nara_reflect::ComponentPropertyKey::String(s) => s.capacity(),
        _ => 0,
    };
    let anchor_bytes = |a: &nara_reflect::InsertAnchor| match a {
        nara_reflect::InsertAnchor::Before(k) | nara_reflect::InsertAnchor::After(k) => {
            key_bytes(k)
        }
        _ => 0,
    };
    entries::<nara_reflect::ComponentPropertyKey, ()>(patch.remove.len())
        + patch.remove.iter().map(key_bytes).sum::<usize>()
        + vector(&patch.insert)
        + patch
            .insert
            .iter()
            .map(|ins| anchor_bytes(&ins.anchor) + ins.value.as_ron().len())
            .sum::<usize>()
        + vector(&patch.reorder)
        + patch
            .reorder
            .iter()
            .map(|re| key_bytes(&re.key) + anchor_bytes(&re.anchor))
            .sum::<usize>()
        + entries::<
            nara_reflect::ComponentPropertyKey,
            std::collections::BTreeMap<String, nara_scene::authoring::RawRon>,
        >(patch.patch.len())
        + patch
            .patch
            .iter()
            .map(|(k, fields)| {
                key_bytes(k)
                    + entries::<String, nara_scene::authoring::RawRon>(fields.len())
                    + fields
                        .iter()
                        .map(|(fp, raw)| fp.capacity() + raw.as_ron().len())
                        .sum::<usize>()
            })
            .sum::<usize>()
}

fn row_bytes(row: &SceneEntity) -> usize {
    let components =
        |items: &std::collections::BTreeMap<nara_reflect::ComponentTypeId, SceneComponent>| {
            entries::<nara_reflect::ComponentTypeId, SceneComponent>(items.len())
                + items
                    .iter()
                    .map(|(id, item)| {
                        id.as_str().len()
                            + match item {
                                SceneComponent::Known { value, .. } => value_bytes(value),
                                SceneComponent::Unknown(record) => {
                                    record.type_id.as_str().len() + record.raw.as_ron().len()
                                }
                            }
                    })
                    .sum::<usize>()
        };
    let prefab = row.prefab.as_ref().map_or(0, |mount| {
        entries::<String, nara_scene::authoring::RawRon>(mount.overrides.len())
            + mount
                .overrides
                .iter()
                .map(|(path, raw)| path.capacity() + raw.as_ron().len())
                .sum::<usize>()
            + entries::<String, nara_scene::authoring::OverrideBaseline>(
                mount.override_baselines.len(),
            )
            + mount
                .override_baselines
                .iter()
                .map(|(path, base)| {
                    path.capacity() + base.value.as_ref().map_or(0, |r| r.as_ron().len())
                })
                .sum::<usize>()
            + entries::<String, nara_scene::authoring::RawKeyedListPatch>(
                mount.keyed_list_patches.len(),
            )
            + mount
                .keyed_list_patches
                .iter()
                .map(|(path, patch)| path.capacity() + raw_keyed_list_patch_bytes(patch))
                .sum::<usize>()
            + components(&mount.added_components)
            + entries::<nara_reflect::ComponentTypeId, ()>(mount.removed_components.len())
            + mount
                .removed_components
                .iter()
                .map(|id| id.as_str().len())
                .sum::<usize>()
    });
    row.name.capacity() + components(&row.components) + prefab
}

fn value_bytes(value: &ComponentValue) -> usize {
    use ComponentValue as Value;
    match value {
        Value::String(value) => value.capacity(),
        Value::List(values) => vector(values) + values.iter().map(value_bytes).sum::<usize>(),
        Value::Map(values) => {
            entries::<String, Value>(values.len())
                + values
                    .iter()
                    .map(|(name, value)| name.capacity() + value_bytes(value))
                    .sum::<usize>()
        }
        Value::PackedU16(values) => vector(values),
        Value::PackedU32(values) => vector(values),
        Value::PackedI32(values) => vector(values),
        Value::PackedF32(values) => vector(values),
        Value::Bytes(values) => vector(values),
        _ => 0,
    }
}

pub(super) fn preview_bytes(status: &ProposalStatus) -> usize {
    let diffs = status
        .diffs
        .iter()
        .flat_map(|diff| diff.before.iter().chain(&diff.after))
        .map(snapshot_entity)
        .sum::<usize>();
    let checks = status
        .placement_checks
        .iter()
        .flat_map(|check| check.results())
        .map(|check| match check {
            SpatialQueryResult::Conflict { detail } => detail.capacity(),
            SpatialQueryResult::Unknown { reason } => reason.capacity(),
            SpatialQueryResult::Clear => 0,
        })
        .sum::<usize>();
    512 + vector(&status.diffs)
        + vector(&status.placement_checks)
        + vector(&status.conflict_entities)
        + diffs
        + checks
        + status.message.as_ref().map_or(0, String::capacity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::{AssetId, DocumentId, EntityUuid};
    use nara_reflect::{ComponentSchemaVersion, InsertAnchor};
    use nara_scene::authoring::{
        OverrideBaseline, PrefabInstance, RawKeyedListInsert, RawKeyedListPatch, RawRon,
        prefab::{PrefabEdgeKind, PrefabGraphEdge},
    };

    #[test]
    fn a_p2_7_cut_bytes_accounts_for_prefab_chains_override_baselines_and_keyed_list_patches() {
        let doc_id: DocumentId = "97270f99-fd97-483f-a605-a1e7acaea760".parse().unwrap();
        let ent_id: EntityUuid = "11111111-1111-4111-8111-000000000001".parse().unwrap();
        let a1: AssetId = "0193a100-1111-7000-8000-000000000031".parse().unwrap();
        let a2: AssetId = "0193a100-1111-7000-8000-000000000032".parse().unwrap();

        let base_snap = AuthoringSpatialSnapshot {
            snapshot_version: 1,
            document_id: doc_id,
            base_scene_rev: "rev".into(),
            prefab_chains: Vec::new(),
            entities: Vec::new(),
            unresolved_prefabs: Vec::new(),
        };
        let mut mount = SceneEntity::new(ent_id, "Mount");
        mount.prefab = Some(PrefabInstance::new(a1));
        let base_bytes = cut_bytes(&base_snap, &vec![mount.clone()]);

        let mut chain_snap = base_snap.clone();
        chain_snap.prefab_chains.push(vec![
            PrefabGraphEdge {
                from: a1,
                to: a2,
                kind: PrefabEdgeKind::Variant,
            };
            16
        ]);
        assert!(cut_bytes(&chain_snap, &vec![mount.clone()]) > base_bytes);

        let mut rich_mount = mount.clone();
        let inst = rich_mount.prefab.as_mut().unwrap();
        inst.override_baselines.insert(
            "game.Rack.slots".into(),
            OverrideBaseline {
                value: Some(RawRon::from_ron(&format!("\"{}\"", "b".repeat(1024))).unwrap()),
                removed: false,
                schema_version: ComponentSchemaVersion::ONE,
            },
        );
        inst.keyed_list_patches.insert(
            "game.Rack.slots".into(),
            RawKeyedListPatch {
                insert: vec![RawKeyedListInsert {
                    anchor: InsertAnchor::End,
                    value: RawRon::from_ron(&format!("\"{}\"", "p".repeat(2048))).unwrap(),
                }],
                ..Default::default()
            },
        );
        let rich_bytes = cut_bytes(&base_snap, &vec![rich_mount]);
        assert!(
            rich_bytes >= base_bytes + 3072,
            "expected cut_bytes to account for baselines + keyed_list_patches ({rich_bytes} vs {base_bytes})"
        );
    }
}
