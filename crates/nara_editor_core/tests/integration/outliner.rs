use std::{collections::BTreeSet, num::NonZeroUsize};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_editor_core::{
    EditorCommand, EditorDocument, EditorRegistry, EditorSession, HierarchyModel,
    outliner::{
        LiveComponentFilter, LiveOutlinerEntity, LiveOutlinerStamp, OutlinerError, OutlinerLens,
        OutlinerQuery, OutlinerRow, OutlinerScanBudget, OutlinerSnapshot, OutlinerStamp,
        PrefabOverrideCounts, PrefabResolution, SpatialOutlinerRow,
    },
};
use nara_reflect::{ComponentSchemaVersion, ComponentTypeId};
use nara_scene::{
    LiveEntityAddress, SceneInstanceId,
    authoring::{
        PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
        UnknownComponent,
    },
};

fn entity_id(number: usize) -> EntityUuid {
    format!("fc46193e-2e80-4a44-934a-{number:012x}")
        .parse()
        .unwrap()
}

fn document(number: usize) -> SceneDocument {
    SceneDocument::new(DocumentId::try_from_uuid(entity_id(number).as_uuid()).unwrap())
}

fn session(document: SceneDocument) -> EditorSession {
    EditorSession::new(
        EditorDocument::new(document).unwrap(),
        EditorRegistry::default(),
    )
}

fn budget(limit: usize) -> OutlinerScanBudget {
    OutlinerScanBudget {
        max_scanned_entities: NonZeroUsize::new(limit).unwrap(),
    }
}

fn spatial_query(text: &str, folds: &HierarchyModel) -> OutlinerQuery {
    OutlinerQuery::new(OutlinerLens::SpatialTree {
        text: text.into(),
        folds: folds.clone(),
    })
}

fn opaque(component: ComponentTypeId) -> SceneComponent {
    SceneComponent::Unknown(UnknownComponent {
        type_id: component,
        version: ComponentSchemaVersion::ONE,
        raw: RawRon::from_ron("()").unwrap(),
    })
}

fn asset(number: usize, path: &str) -> SceneAssetRecord {
    SceneAssetRecord {
        id: AssetId::try_from_uuid(entity_id(number).as_uuid()).unwrap(),
        hint: VfsPath::new(path).unwrap(),
    }
}

fn mount(number: usize, asset: AssetId) -> SceneEntity {
    let mut entity = SceneEntity::new(entity_id(number), format!("Mount {number}"));
    entity.prefab = Some(PrefabInstance::new(asset));
    entity
}

#[test]
fn flat_100k_scene_resumes_at_exact_scan_boundary_and_rejects_stale_revision() {
    const ENTITY_COUNT: usize = 100_000;
    let mut scene = document(1);
    scene.entities = (1..=ENTITY_COUNT)
        .rev()
        .map(|number| SceneEntity::new(entity_id(number), "Flat row"))
        .collect();
    let mut session = session(scene);
    let snapshot = OutlinerSnapshot::from_session(&session, &BTreeSet::new());
    let folds = HierarchyModel::default();
    let query = spatial_query("", &folds);
    let scan_budget = budget(127);
    let first_page = snapshot.page(&query, scan_budget, None).unwrap();
    let initial_cursor = first_page.next_cursor.clone().unwrap();
    let mut page = first_page;
    let mut expected = 1;
    loop {
        assert_eq!(page.stamp, snapshot.stamp());
        assert_eq!(
            page.scanned_entities,
            (ENTITY_COUNT + 1 - expected).min(127)
        );
        assert_eq!(page.rows.len(), page.scanned_entities);
        for row in page.rows {
            let OutlinerRow::SpatialTree(row) = row else {
                panic!("expected spatial row");
            };
            assert_eq!(row.entity, entity_id(expected));
            assert_eq!((row.parent, row.depth, row.has_children), (None, 0, false));
            expected += 1;
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        assert!(expected <= ENTITY_COUNT);
        page = snapshot.page(&query, scan_budget, Some(&cursor)).unwrap();
    }
    assert_eq!(expected, ENTITY_COUNT + 1);

    session
        .apply(EditorCommand::Rename {
            entity: entity_id(1),
            name: "Renamed".into(),
        })
        .unwrap();
    assert_ne!(
        snapshot.stamp(),
        OutlinerStamp::Authored {
            document: session.document().scene().id,
            revision: session.revision(),
        }
    );
    let refreshed = OutlinerSnapshot::from_session(&session, &BTreeSet::new());
    assert!(matches!(
        refreshed.page(&query, scan_budget, Some(&initial_cursor)),
        Err(OutlinerError::StaleSnapshot)
    ));
}

#[test]
fn spatial_lens_filters_name_and_components_and_jumps_over_folded_subtrees() {
    let mut scene = document(1);
    let parent = SceneEntity::new(entity_id(1), "Root");
    let mut child = SceneEntity::new(entity_id(2), "Lantern");
    child.parent = Some(parent.id);
    let mut grandchild = SceneEntity::new(entity_id(3), "Candle");
    grandchild.parent = Some(child.id);
    let component = ComponentTypeId::new("game.LightSource");
    grandchild
        .components
        .insert(component.clone(), opaque(component));
    let other = SceneEntity::new(entity_id(4), "Other");
    scene.entities = vec![other, grandchild, child, parent];
    let snapshot = OutlinerSnapshot::from_session(&session(scene), &BTreeSet::new());

    let mut folds = HierarchyModel::default();
    let name_query = spatial_query("LANTERN", &folds);
    let first = snapshot.page(&name_query, budget(1), None).unwrap();
    assert!(first.rows.is_empty());
    assert_eq!(first.scanned_entities, 1);
    let second = snapshot
        .page(&name_query, budget(1), first.next_cursor.as_ref())
        .unwrap();
    assert_eq!(
        second.rows,
        [OutlinerRow::SpatialTree(SpatialOutlinerRow {
            entity: entity_id(2),
            parent: Some(entity_id(1)),
            name: "Lantern",
            depth: 1,
            has_children: true,
            collapsed: false,
        })]
    );
    let component_query = spatial_query("LIGHTSOURCE", &folds);
    let matches = snapshot.page(&component_query, budget(4), None).unwrap();
    assert!(matches!(
        matches.rows.as_slice(),
        [OutlinerRow::SpatialTree(row)] if row.entity == entity_id(3) && row.depth == 2
    ));
    assert!(matches!(
        snapshot.page(&component_query, budget(1), second.next_cursor.as_ref()),
        Err(OutlinerError::StaleQuery)
    ));

    let expanded = spatial_query("", &folds);
    let expanded_first = snapshot.page(&expanded, budget(1), None).unwrap();
    folds.toggle(entity_id(1));
    let folded = spatial_query("", &folds);
    assert!(matches!(
        snapshot.page(&folded, budget(1), expanded_first.next_cursor.as_ref()),
        Err(OutlinerError::StaleQuery)
    ));
    let folded_first = snapshot.page(&folded, budget(1), None).unwrap();
    assert!(matches!(
        folded_first.rows.as_slice(),
        [OutlinerRow::SpatialTree(row)] if row.entity == entity_id(1) && row.collapsed
    ));
    let folded_second = snapshot
        .page(&folded, budget(1), folded_first.next_cursor.as_ref())
        .unwrap();
    assert!(matches!(
        folded_second.rows.as_slice(),
        [OutlinerRow::SpatialTree(row)] if row.entity == entity_id(4)
    ));
    assert_eq!(folded_second.scanned_entities, 1);
    assert!(folded_second.next_cursor.is_none());
    let expanded_second = snapshot
        .page(&expanded, budget(1), expanded_first.next_cursor.as_ref())
        .unwrap();
    assert!(matches!(
        expanded_second.rows.as_slice(),
        [OutlinerRow::SpatialTree(row)] if row.entity == entity_id(2)
    ));
}

#[test]
fn prefab_lens_groups_mounts_and_reports_sparse_edits_and_resolution() {
    let lower = asset(11, "lower.prefab.ron");
    let higher = asset(12, "higher.prefab.ron");
    let mut scene = document(1);
    scene.assets.insert("lower".into(), lower.clone());
    scene.assets.insert("higher".into(), higher.clone());
    let mut edited = mount(3, lower.id);
    let local = ComponentTypeId::new("game.Local");
    edited.components.insert(local.clone(), opaque(local));
    let prefab = edited.prefab.as_mut().unwrap();
    prefab
        .overrides
        .insert("game.Example::field".into(), RawRon::from_ron("4").unwrap());
    let added = ComponentTypeId::new("game.Added");
    prefab.added_components.insert(added.clone(), opaque(added));
    prefab
        .removed_components
        .insert(ComponentTypeId::new("game.Removed"));
    scene.entities = vec![edited, mount(1, higher.id), mount(2, lower.id)];
    let snapshot = OutlinerSnapshot::from_session(&session(scene), &[higher.id].into());

    let all = OutlinerQuery::new(OutlinerLens::PrefabSource { asset: None });
    let page = snapshot.page(&all, budget(3), None).unwrap();
    assert_eq!(page.scanned_entities, 3);
    let expected_overrides = PrefabOverrideCounts {
        fields: 1,
        added_components: 2,
        removed_components: 1,
    };
    assert!(matches!(
        page.rows.as_slice(),
        [
            OutlinerRow::PrefabSource(first),
            OutlinerRow::PrefabSource(second),
            OutlinerRow::PrefabSource(third),
        ] if first.asset == lower.id && second.asset == lower.id && third.asset == higher.id
            && first.instance == entity_id(2) && second.instance == entity_id(3)
            && second.name == "Mount 3"
            && second.resolution == PrefabResolution::Unresolved
            && second.overrides == expected_overrides
            && third.resolution == PrefabResolution::Missing
    ));
    let only_higher = OutlinerQuery::new(OutlinerLens::PrefabSource {
        asset: Some(higher.id),
    });
    let page = snapshot.page(&only_higher, budget(1), None).unwrap();
    assert!(matches!(
        page.rows.as_slice(),
        [OutlinerRow::PrefabSource(row)] if row.instance == entity_id(1)
    ));
    assert_eq!(page.scanned_entities, 1);
    assert!(page.next_cursor.is_none());
}

#[test]
fn prefab_lens_uses_authored_mounts_while_spatial_lens_uses_projected_children() {
    let asset = asset(11, "prop.prefab.ron");
    let mut source = document(12);
    let root = SceneEntity::new(entity_id(4), "Source");
    let mut child = SceneEntity::new(entity_id(5), "Inherited child");
    child.parent = Some(root.id);
    source.entities = vec![root, child];
    let mut scene = document(1);
    scene.assets.insert("prop".into(), asset.clone());
    scene.entities.push(mount(1, asset.id));
    let mut session = session(scene);
    session.set_prefabs([(asset.id, source)].into()).unwrap();
    let snapshot = OutlinerSnapshot::from_session(&session, &BTreeSet::new());
    let prefab = OutlinerQuery::new(OutlinerLens::PrefabSource { asset: None });
    let page = snapshot.page(&prefab, budget(2), None).unwrap();
    assert_eq!(page.scanned_entities, 1);
    assert!(matches!(
        page.rows.as_slice(),
        [OutlinerRow::PrefabSource(row)] if row.resolution == PrefabResolution::Resolved
    ));
    let spatial = spatial_query("inherited", &HierarchyModel::default());
    let page = snapshot.page(&spatial, budget(2), None).unwrap();
    assert!(matches!(
        page.rows.as_slice(),
        [OutlinerRow::SpatialTree(row)]
            if row.name == "Inherited child" && row.parent == Some(entity_id(1)) && row.depth == 1
    ));
}

fn live_entity(instance: u64, entity: usize, components: &[&str]) -> LiveOutlinerEntity {
    LiveOutlinerEntity {
        address: LiveEntityAddress {
            instance: SceneInstanceId::from_raw(instance),
            entity: entity_id(entity),
        },
        name: format!("Live {instance}:{entity}"),
        components: components
            .iter()
            .map(|name| ComponentTypeId::new(*name))
            .collect(),
    }
}

#[test]
fn live_lens_filters_components_without_collapsing_same_uuid_across_instances() {
    let rows = vec![
        live_entity(2, 1, &["game.Camera", "game.Active"]),
        live_entity(1, 4, &["game.Camera", "game.Hidden", "game.Active"]),
        live_entity(1, 3, &["game.Active"]),
        live_entity(1, 2, &["game.Camera"]),
        live_entity(1, 1, &["game.Light", "game.Active"]),
    ];
    let stamp = LiveOutlinerStamp {
        session_epoch: 12,
        snapshot_sequence: 13,
    };
    let snapshot = OutlinerSnapshot::from_live(stamp, rows.clone()).unwrap();
    let filter = LiveComponentFilter {
        all_of: [ComponentTypeId::new("game.Active")].into(),
        any_of: [
            ComponentTypeId::new("game.Camera"),
            ComponentTypeId::new("game.Light"),
        ]
        .into(),
        none_of: [ComponentTypeId::new("game.Hidden")].into(),
        ..LiveComponentFilter::default()
    };
    let query = OutlinerQuery::new(OutlinerLens::LiveQuery(filter.clone()));
    let first = snapshot.page(&query, budget(1), None).unwrap();
    assert_eq!(first.stamp, OutlinerStamp::Live(stamp));
    assert_eq!(first.rows, [OutlinerRow::LiveQuery(&rows[4])]);
    let middle = snapshot
        .page(&query, budget(3), first.next_cursor.as_ref())
        .unwrap();
    assert!(middle.rows.is_empty());
    assert_eq!(middle.scanned_entities, 3);
    let last = snapshot
        .page(&query, budget(1), middle.next_cursor.as_ref())
        .unwrap();
    assert_eq!(last.rows, [OutlinerRow::LiveQuery(&rows[0])]);
    assert!(last.next_cursor.is_none());

    let only_second = OutlinerQuery::new(OutlinerLens::LiveQuery(LiveComponentFilter {
        instance: Some(SceneInstanceId::from_raw(2)),
        ..filter
    }));
    let second = snapshot.page(&only_second, budget(5), None).unwrap();
    assert_eq!(second.rows, [OutlinerRow::LiveQuery(&rows[0])]);

    let next = OutlinerSnapshot::from_live(
        LiveOutlinerStamp {
            snapshot_sequence: 14,
            ..stamp
        },
        rows.clone(),
    )
    .unwrap();
    assert_ne!(next.stamp(), snapshot.stamp());
    assert!(matches!(
        next.page(&query, budget(1), first.next_cursor.as_ref()),
        Err(OutlinerError::StaleSnapshot)
    ));
    assert!(matches!(
        OutlinerSnapshot::from_live(stamp, vec![rows[0].clone(), rows[0].clone()]),
        Err(OutlinerError::DuplicateLiveAddress(address)) if address == rows[0].address
    ));
    let incompatible = OutlinerQuery::new(OutlinerLens::PrefabSource { asset: None });
    assert!(matches!(
        snapshot.page(&incompatible, budget(1), None),
        Err(OutlinerError::LensUnavailable)
    ));
}
