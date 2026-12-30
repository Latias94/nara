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
