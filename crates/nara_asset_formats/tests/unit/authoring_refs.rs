use super::*;

fn id(number: u128) -> AssetId {
    AssetId::try_from_uuid(uuid::Uuid::from_u128(number)).unwrap()
}

fn path(name: &str) -> VfsPath {
    VfsPath::new(name).unwrap()
}

fn file(name: &str) -> AuthoringDocKey {
    AuthoringDocKey::Path(path(name))
}

fn document(
    source: AuthoringDocKey,
    targets: impl IntoIterator<Item = AuthoringRefTarget>,
) -> AuthoringDocRecord {
    let source_path = match &source {
        AuthoringDocKey::Asset(_) => None,
        AuthoringDocKey::Path(path) => Some(path.clone()),
    };
    let edges = targets
        .into_iter()
        .map(|target| AuthoringRefEdge {
            source: source.clone(),
            source_path: None,
            owner: "player".into(),
            field_path: "Sprite.image".into(),
            target,
            kind: AuthoringRefKind::ExactStructured,
            rewritable: true,
            source_revision: 0,
            from_unsaved_overlay: false,
        })
        .collect();
    AuthoringDocRecord {
        source,
        source_path,
        source_revision: 1,
        opaque: false,
        edges,
    }
}

#[cfg(feature = "authoring")]
#[test]
fn a01_move_distinguishes_full_paths_dirty_scenes_comments_and_opaque_files() {
    let (id_a, id_b) = (id(1), id(2));
    let icon = path("dir_a/icon.png");
    let mut graph = AuthoringReferenceGraph::new();
    graph.register_asset(id_a, icon.clone());
    graph.register_asset(id_b, path("dir_b/icon.png"));

    let prefab = file("player.prefab.ron");
    let scene = file("world.scene.ron");
    let opaque = file("data.custombin");
    let mut saved = document(prefab.clone(), [AuthoringRefTarget::AssetId(id_a)]);
    saved.edges[0].rewritable = false;
    graph.upsert_disk_document(saved);
    graph.upsert_disk_document(document(scene.clone(), []));
    let mut dirty = document(scene.clone(), [AuthoringRefTarget::Path(icon.clone())]);
    dirty.source_revision = 8;
    graph.upsert_unsaved_overlay(dirty);

    let comments = format!(
        r#"[
        // (kind: "path", value: "dir_a/icon.png"),
        /* outer /* nested */ (kind: "stable_id", value: "{id_a}"), */
    ]"#
    );
    let targets = extract_structured_ron_refs(
        &comments,
        &crate::AssetPathScope::ROOT,
        |refs: Vec<crate::AssetRef>| refs,
    )
    .unwrap();
    assert!(targets.is_empty());
    graph.upsert_disk_document(document(file("comments.ron"), targets));
    graph.upsert_disk_document(AuthoringDocRecord {
        opaque: true,
        ..document(opaque.clone(), [])
    });

    let destination = path("dir_c/icon.png");
    let report = graph.move_impact(id_a, &destination);
    assert_eq!(report.asset, id_a);
    assert_eq!(report.old_path, Some(icon.clone()));
    assert_eq!(report.new_path, destination);
    assert_eq!(report.target_path_conflict, None);
    assert_eq!(report.unknown_opaque_docs, [opaque]);
    assert!(report.hint_refs.is_empty());
    assert!(report.heuristic_refs.is_empty());
    assert_eq!(report.exact_refs.len(), 2);
    let saved = &report.exact_refs[0];
    assert_eq!(saved.source, prefab);
    assert_eq!(saved.target, AuthoringRefTarget::AssetId(id_a));
    assert!(!saved.from_unsaved_overlay);
    assert!(!saved.rewritable);
    let dirty = &report.exact_refs[1];
    assert_eq!(dirty.source, scene);
    assert_eq!(dirty.source_path, Some(path("world.scene.ron")));
    assert_eq!(dirty.source_revision, 8);
    assert!(dirty.from_unsaved_overlay && dirty.rewritable);
    assert_eq!(dirty.target, AuthoringRefTarget::Path(icon.clone()));
    assert_eq!(
        graph.direct_dependents(&AuthoringRefTarget::Path(icon)),
        report.exact_refs
    );
    assert!(
        graph
            .direct_dependents(&AuthoringRefTarget::AssetId(id_b))
            .is_empty()
    );
}

#[cfg(feature = "authoring")]
#[test]
fn ron_extracts_only_selected_fields_and_preserves_comment_markers_in_strings() {
    #[derive(serde::Deserialize)]
    struct Sprite {
        label: String,
        image: crate::AssetRef,
        material: crate::AssetRef,
    }

    let text = r#"(
        label: "雪 \"//\" /* literal */",
        image: /* one /* two */ three */ (kind: "path", value: "icon.png"),
        material: (kind: "stable_id", value: "00000000-0000-0000-0000-000000000001"),
    )"#;
    let scope = crate::AssetPathScope::under(crate::AssetSourcePath::new("dir_a").unwrap());
    let refs = extract_structured_ron_refs(text, &scope, |sprite: Sprite| {
        assert_eq!(sprite.label, "雪 \"//\" /* literal */");
        [sprite.image, sprite.material]
    })
    .unwrap();
    assert_eq!(
        refs,
        [
            AuthoringRefTarget::Path(path("dir_a/icon.png")),
            AuthoringRefTarget::AssetId(id(1)),
        ]
    );
    assert!(
        extract_structured_ron_refs("[] /* unclosed", &scope, |refs: Vec<crate::AssetRef>| refs)
            .is_err()
    );
}

#[test]
fn overlay_shadows_the_entire_record_and_clearing_restores_the_latest_disk_state() {
    let mut graph = AuthoringReferenceGraph::new();
    let scene = file("world.scene.ron");
    let old = AuthoringRefTarget::AssetId(id(1));
    let edited = AuthoringRefTarget::AssetId(id(2));
    graph.upsert_disk_document(document(scene.clone(), [old.clone()]));
    graph.upsert_unsaved_overlay(document(scene.clone(), [edited.clone()]));
    assert!(graph.direct_dependents(&old).is_empty());
    assert_eq!(
        graph.direct_dependencies(&scene),
        graph.direct_dependents(&edited)
    );
    graph.clear_unsaved_overlay(&scene);
    assert!(graph.direct_dependents(&edited).is_empty());
    assert!(!graph.direct_dependents(&old)[0].from_unsaved_overlay);

    graph.upsert_unsaved_overlay(document(scene.clone(), []));
    graph.upsert_disk_document(AuthoringDocRecord {
        opaque: true,
        source_revision: 9,
        ..document(scene.clone(), [edited.clone()])
    });
    assert!(graph.direct_dependencies(&scene).is_empty());
    assert!(graph.direct_dependents(&edited).is_empty());
    assert!(graph.opaque_documents().is_empty());
    graph.clear_all_overlays();
    assert_eq!(graph.opaque_documents(), std::slice::from_ref(&scene));
    assert_eq!(graph.direct_dependents(&edited)[0].source_revision, 9);
    graph.remove_disk_document(&scene);
    assert!(graph.direct_dependents(&edited).is_empty());
    assert!(graph.opaque_documents().is_empty());
}

#[test]
fn reverse_index_tracks_distinct_fields_through_reordered_and_replaced_snapshots() {
    let mut graph = AuthoringReferenceGraph::new();
    let scene = file("world.scene.ron");
    let target = AuthoringRefTarget::AssetId(id(1));
    let other = AuthoringRefTarget::AssetId(id(2));
    let mut saved = document(
        scene.clone(),
        [target.clone(), other.clone(), target.clone()],
    );
    saved.edges[0].field_path = "Sprite.mask".into();
    graph.upsert_disk_document(saved);
    let fields = |graph: &AuthoringReferenceGraph| {
        graph
            .direct_dependents(&target)
            .into_iter()
            .map(|edge| edge.field_path)
            .collect::<Vec<_>>()
    };
    assert_eq!(fields(&graph), ["Sprite.image", "Sprite.mask"]);
    let mut dirty = document(scene.clone(), [target.clone()]);
    dirty.edges[0].field_path = "Sprite.preview".into();
    graph.upsert_unsaved_overlay(dirty);
    assert_eq!(fields(&graph), ["Sprite.preview"]);
    assert!(graph.direct_dependents(&other).is_empty());
    graph.upsert_unsaved_overlay(document(scene.clone(), [other]));
    assert!(fields(&graph).is_empty());
    graph.clear_unsaved_overlay(&scene);
    assert_eq!(fields(&graph), ["Sprite.image", "Sprite.mask"]);
    graph.upsert_disk_document(document(scene, []));
    assert!(fields(&graph).is_empty());
}

#[test]
fn mixed_path_and_id_cycles_exclude_the_root_in_both_directions() {
    let mut graph = AuthoringReferenceGraph::new();
    let [a, b, c] = [3, 2, 1].map(|n| AuthoringDocKey::Asset(id(n)));
    graph.register_asset(id(3), path("a.ron"));
    graph.register_asset(id(2), path("b.ron"));
    let to_b = AuthoringRefTarget::Path(path("b.ron"));
    graph.upsert_disk_document(document(
        c.clone(),
        [AuthoringRefTarget::Path(path("a.ron"))],
    ));
    graph.upsert_disk_document(document(a.clone(), [to_b.clone(), to_b]));
    graph.upsert_disk_document(document(b.clone(), [AuthoringRefTarget::AssetId(id(1))]));
    assert_eq!(graph.direct_dependencies(&a).len(), 1);
    assert_eq!(
        graph.recursive_dependencies(&file("a.ron")),
        [c.clone(), b.clone()]
    );
    assert_eq!(
        graph.recursive_dependents(&AuthoringRefTarget::AssetId(id(3))),
        [c.clone(), b.clone()]
    );

    graph.upsert_unsaved_overlay(document(file("b.ron"), []));
    assert_eq!(graph.recursive_dependencies(&a), [file("b.ron")]);
    assert_eq!(
        graph.recursive_dependents(&AuthoringRefTarget::AssetId(id(3))),
        [c]
    );
    graph.remove_disk_document(&b);
    graph.clear_all_overlays();
    assert_eq!(graph.recursive_dependencies(&a), [b]);
}

#[test]
fn move_reports_conflicts_and_keeps_advisory_evidence_separate() {
    let mut graph = AuthoringReferenceGraph::new();
    let (a, b) = (path("dir_a/icon.png"), path("dir_b/icon.png"));
    graph.register_asset(id(1), a.clone());
    graph.register_asset(id(2), b.clone());
    let mut doc = document(
        file("sprite.ron"),
        [
            AuthoringRefTarget::Path(a.clone()),
            AuthoringRefTarget::AssetId(id(1)),
            AuthoringRefTarget::Path(b.clone()),
        ],
    );
    doc.edges[0].kind = AuthoringRefKind::PathHint;
    doc.edges[1].kind = AuthoringRefKind::HeuristicText;
    graph.upsert_disk_document(doc);
    let report = graph.move_impact(id(1), &b);
    assert_eq!(report.target_path_conflict, Some(id(2)));
    assert_eq!(graph.move_impact(id(1), &a).target_path_conflict, None);
    assert!(report.exact_refs.is_empty());
    assert_eq!(report.hint_refs.len(), 1);
    assert_eq!(report.hint_refs[0].kind, AuthoringRefKind::PathHint);
    assert_eq!(report.heuristic_refs.len(), 1);
    assert_eq!(
        report.heuristic_refs[0].kind,
        AuthoringRefKind::HeuristicText
    );
}

#[test]
fn rebinding_and_unregistering_drop_stale_aliases_without_losing_authored_edges() {
    let mut graph = AuthoringReferenceGraph::new();
    let (a, b) = (path("a.png"), path("b.png"));
    let target = AuthoringRefTarget::Path(a.clone());
    graph.upsert_disk_document(document(file("sprite.ron"), [target.clone()]));
    graph.register_asset(id(1), a.clone());
    graph.register_asset(id(2), b.clone());
    graph.register_asset(id(2), a.clone());
    assert_eq!(graph.resolve_path(&b), None);
    assert_eq!(graph.resolve_id(id(1)), None);
    assert_eq!(graph.resolve_id(id(2)), Some(&a));
    assert!(
        graph
            .direct_dependents(&AuthoringRefTarget::AssetId(id(1)))
            .is_empty()
    );
    assert_eq!(
        graph
            .direct_dependents(&AuthoringRefTarget::AssetId(id(2)))
            .len(),
        1
    );
    graph.unregister_asset(id(2));
    assert_eq!(graph.resolve_path(&a), None);
    assert_eq!(graph.resolve_id(id(2)), None);
    assert_eq!(graph.direct_dependents(&target).len(), 1);
}
