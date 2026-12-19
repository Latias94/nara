#![cfg(feature = "authoring")]
use nara_core::{AssetId, EntityUuid};
use nara_reflect::ComponentSchemaCatalog;
use nara_scene_data::authoring::{
    SceneDocument, SceneEntity,
    prefab::{
        MAX_PREFAB_VARIANT_DEPTH, PrefabVariant, PrefabVariantError, resolve_prefab_variant_chain,
    },
};
use uuid::Uuid;

#[path = "prefab_variant/migration.rs"]
mod migration;
#[path = "prefab_variant/reconcile.rs"]
mod reconcile;

fn asset(i: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(i)).unwrap()
}
fn entity(i: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(i)).unwrap()
}
fn layer(i: u128, parent: u128) -> SceneDocument {
    let mut doc = SceneDocument::new(Uuid::from_u128(i).to_string().parse().unwrap());
    doc.variant = Some(PrefabVariant::new(asset(parent)));
    doc
}
fn base() -> SceneDocument {
    let mut doc = layer(1, 1);
    doc.variant = None;
    doc.entities.push(SceneEntity::new(entity(1), "Base"));
    doc
}

#[test]
fn self_and_indirect_cycles_stop_before_reloading_the_leaf() {
    let schemas = ComponentSchemaCatalog::default();
    for parent in [1, 2] {
        let result = resolve_prefab_variant_chain(asset(1), &layer(1, parent), &schemas, |id| {
            assert_ne!(id, asset(1));
            Ok::<_, String>(if id == asset(2) {
                layer(2, 3)
            } else {
                layer(3, 1)
            })
        });
        assert!(
            matches!(result, Err(PrefabVariantError::InheritanceCycle {asset: id}) if id == asset(1))
        );
    }
}

#[test]
fn depth_counts_edges_and_stops_before_the_seventeenth_read() {
    let schemas = ComponentSchemaCatalog::default();
    for depth in [16, 17] {
        let mut reads = 0;
        let result = resolve_prefab_variant_chain(asset(1), &layer(1, 2), &schemas, |id| {
            reads += 1;
            let i = id.as_uuid().as_u128();
            Ok::<_, String>(if i == depth + 1 {
                base()
            } else {
                layer(i, i + 1)
            })
        });
        assert_eq!(reads, MAX_PREFAB_VARIANT_DEPTH);
        if depth == 16 {
            assert_eq!(result.unwrap().entities, base().entities);
        } else {
            assert!(matches!(result, Err(PrefabVariantError::DepthExceeded)));
        }
    }
}

#[test]
fn structural_edits_reject_root_removal_duplicate_ids_and_dangling_parents() {
    for (id, parent) in [
        (1, Some(1)),
        (2, None),
        (2, Some(3)),
        (2, Some(2)),
        (3, Some(1)),
    ] {
        let mut doc = layer(2, 1);
        let variant = doc.variant.as_mut().unwrap();
        let mut child = SceneEntity::new(entity(id), "Child");
        child.parent = parent.map(entity);
        variant.added_children.push(child);
        if id == 3 {
            variant.removed_children.insert(entity(1));
        }
        assert!(
            resolve_prefab_variant_chain(
                asset(2),
                &doc,
                &ComponentSchemaCatalog::default(),
                |_| Ok::<_, String>(base())
            )
            .is_err()
        );
    }
}

#[test]
fn unchanged_reference_prefabs_have_no_variant_payload() {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for path in [
        "reference-game/assets/power-cell.prefab.ron",
        "reference-game-3d/assets/work-light.prefab.ron",
    ] {
        let ron = std::fs::read_to_string(workspace.join(path)).unwrap();
        let doc = SceneDocument::parse(&ron).unwrap();
        assert!(doc.variant.is_none());
        let encoded = doc.to_ron().unwrap();
        assert!(!encoded.contains("variant:"));
        assert_eq!(SceneDocument::parse(&encoded).unwrap(), doc);
    }
}
