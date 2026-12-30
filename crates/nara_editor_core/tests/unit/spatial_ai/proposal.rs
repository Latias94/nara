use std::sync::atomic::{AtomicUsize, Ordering};

use nara_core::{Quat, Vec3};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{authoring::SceneDocument, spatial::Transform};

use super::review::{check_reads, derived_reads};
use super::*;
use crate::{EditorDocument, EditorRegistry};

fn session() -> (EditorSession, EntityUuid) {
    let mut document = SceneDocument::new("13299ef7-45b8-46c8-9c5e-0afe10539ae2".parse().unwrap());
    let id = "eacc9233-14de-434b-b8ba-96a74e659710".parse().unwrap();
    let mut entity = SceneEntity::new(id, "Root");
    entity.set(&Transform::IDENTITY).unwrap();
    document.entities.push(entity);
    (
        EditorSession::new(
            EditorDocument::new(document).unwrap(),
            EditorRegistry::new(
                [Transform::type_schema().unwrap()],
                ComponentSchemaCatalog::default(),
            )
            .unwrap(),
        ),
        id,
    )
}

fn draft(
    cut: &AuthoringSpatialSnapshot,
    entity: EntityUuid,
    id: impl Into<String>,
) -> SubmitProposalWire {
    SubmitProposalWire {
        proposal_id: id.into(),
        document_id: cut.document_id,
        base_scene_rev: cut.base_scene_rev.clone(),
        expected_entity_revs: cut.expected_entity_revs([entity]),
        spatial_read_revs: cut.spatial_read_revs([entity]),
        ops: vec![ProposalOpWire::SetTransform {
            entity,
            translation: Vec3::X,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        }],
        verify_badges: None,
        summary: None,
    }
}

#[test]
fn unified_pose_rejects_invalid_quaternions_and_nonfinite_vectors_before_admission() {
    let (session, entity) = session();
    let mut store = ProposalStore::default();
    let cut = store.observe(&session);
    let invalid_poses = [
        Transform::from_rotation(Quat::from_xyzw(0.0, 0.0, 0.0, 0.0)),
        Transform::from_rotation(Quat::from_xyzw(0.0, 0.0, 0.0, 2.0)),
        Transform::from_rotation(Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0)),
        Transform::from_rotation(Quat::from_xyzw(0.0, f32::INFINITY, 0.0, 1.0)),
        Transform::from_translation(Vec3::new(1.0, 2.0, f32::INFINITY)),
        Transform::from_scale(Vec3::new(1.0, 2.0, f32::NAN)),
    ];
    for (index, pose) in invalid_poses.into_iter().enumerate() {
        let mut proposal = draft(&cut, entity, format!("invalid-pose-{index}"));
        proposal.ops[0] = ProposalOpWire::SetTransform {
            entity,
            translation: pose.translation,
            rotation: pose.rotation,
            scale: pose.scale,
        };
        assert_eq!(
            operations::lower(&session, &[&proposal.ops[0]])
                .unwrap_err()
                .code,
            Code::InvalidRequest
        );
        assert_eq!(
            store.submit(proposal, Some(&session)).unwrap_err().code,
            Code::InvalidRequest
        );
        assert!(store.active.is_empty());
        assert_eq!(store.active_bytes, 0);
        assert_eq!(session.authoring_snapshot(), cut);
        assert!(!session.can_undo());
    }
    for rotation in [Quat::from_rotation_z(0.7), -Quat::from_rotation_z(0.7)] {
        let operation = ProposalOpWire::SetTransform {
            entity,
            translation: Vec3::new(2.0, 3.0, 4.0),
            rotation,
            scale: Vec3::new(-2.0, 3.0, 4.0),
        };
        assert!(operations::lower(&session, &[&operation]).is_ok());
    }
}

#[test]
fn snapshot_v1_and_preview_budgets_charge_affine_and_order_row_capacity() {
    let (session, _) = session();
    let mut snapshot = session.authoring_snapshot();
    assert_eq!(snapshot.snapshot_version, 1);
    snapshot.entities[0].local_render_order_2d = Some(Default::default());
    snapshot.entities[0].world_render_order_2d = Some(Default::default());
    let rows = Vec::new();
    let before = budget::cut_bytes(&snapshot, &rows);
    let capacity = snapshot.entities.capacity();
    snapshot.entities.reserve(32);
    let added = (snapshot.entities.capacity() - capacity) * size_of::<SpatialSnapshotEntity>();
    assert!(added > 0);
    assert_eq!(budget::cut_bytes(&snapshot, &rows) - before, added);
    let row = snapshot.entities[0].clone();
    let mut status = ProposalStatus::new("spatial-row-budget", snapshot.document_id);
    status.diffs = vec![
        ProposalDiff {
            entity: row.entity,
            before: Some(row.clone()),
            after: Some(row),
        };
        MAX_PREVIEW_BYTES / size_of::<ProposalDiff>() + 1
    ];
    assert!(budget::preview_bytes(&status) > MAX_PREVIEW_BYTES);
    status.limit_preview();
    assert!(status.diffs.is_empty());
    assert!(budget::preview_bytes(&status) <= MAX_PREVIEW_BYTES);
}

#[test]
fn promotion_requires_a_successful_review_for_the_document_and_targets() {
    let (session, entity) = session();
    let mut store = ProposalStore::default();
    let cut = store.observe(&session);
    let document = cut.document_id;
    let other_document = "13299ef7-45b8-46c8-9c5e-0afe10539ae3".parse().unwrap();
    let entities = BTreeSet::from([entity]);
    store
        .submit(draft(&cut, entity, "review"), Some(&session))
        .unwrap();

    assert!(
        store
            .validate_promotion("review", document, &entities)
            .is_err()
    );
    assert!(
        store
            .prepare_promotion("review", &session, BTreeSet::new())
            .is_err()
    );
    assert!(
        store
            .validate_promotion("review", document, &entities)
            .is_err()
    );

    store
        .prepare_promotion("review", &session, entities.clone())
        .unwrap();
    assert!(
        store
            .validate_promotion("review", document, &entities)
            .is_ok()
    );
    assert!(
        store
            .validate_promotion("other", document, &entities)
            .is_err()
    );
    assert!(
        store
            .validate_promotion("review", other_document, &entities)
            .is_err()
    );
    assert!(
        store
            .validate_promotion("review", document, &BTreeSet::new())
            .is_err()
    );
    store.finish_promotion("review", other_document);
    assert_eq!(
        store.status("review", Some(&session)).unwrap().state,
        State::Pending
    );

    store.release_promotion();
    assert!(
        store
            .validate_promotion("review", document, &entities)
            .is_err()
    );
}

#[test]
fn queue_count_is_bounded_and_terminal_entries_leave_only_recent_receipts() {
    let (session, entity) = session();
    let mut store = ProposalStore::default();
    let cut = store.observe(&session);
    for index in 0..MAX_ACTIVE_PROPOSALS {
        let status = store
            .submit(draft(&cut, entity, index.to_string()), Some(&session))
            .unwrap();
        assert_eq!(status.state, State::Pending);
        assert!(!status.diffs.is_empty());
    }
    let rejected = store
        .submit(draft(&cut, entity, "overflow"), Some(&session))
        .unwrap_err();
    assert_eq!(rejected.code, Code::Conflict);
    let bytes = store.active_bytes;
    let receipt = store.finish("0", State::Accepted).unwrap();
    assert!(store.active_bytes < bytes);
    assert!(receipt.diffs.is_empty() && receipt.placement_checks.is_empty());
    assert!(receipt.verify_badges.is_none() && receipt.assessed_scene_rev.is_none());
    assert_eq!(
        store
            .submit(draft(&cut, entity, "0"), Some(&session))
            .unwrap(),
        receipt
    );
    let mut different = draft(&cut, entity, "0");
    different.summary = Some("a distinct payload".into());
    assert_eq!(
        store.submit(different, Some(&session)).unwrap_err().code,
        Code::Conflict
    );

    for index in 0..MAX_RECEIPTS {
        let id = format!("retired-{index}");
        store
            .submit(draft(&cut, entity, id.clone()), Some(&session))
            .unwrap();
        store.finish(&id, State::Rejected).unwrap();
    }
    assert_eq!(store.active.len(), MAX_ACTIVE_PROPOSALS - 1);
    assert_eq!(store.receipts.len(), MAX_RECEIPTS);
    assert_eq!(
        store.status("0", Some(&session)).unwrap_err().code,
        Code::NotFound
    );
    assert_eq!(
        store
            .status(&format!("retired-{}", MAX_RECEIPTS - 1), Some(&session))
            .unwrap()
            .state,
        State::Rejected
    );
}

#[test]
fn retained_payload_bytes_limit_admission_before_the_count_cap() {
    let (session, entity) = session();
    let mut store = ProposalStore::default();
    let cut = store.observe(&session);
    for index in 0..4 {
        let mut proposal = draft(&cut, entity, index.to_string());
        let mut summary = String::with_capacity(MAX_ACTIVE_BYTES / 4);
        summary.push_str("memory reserved by a local caller");
        proposal.summary = Some(summary);
        let result = store.submit(proposal, Some(&session));
        if index < 3 {
            assert_eq!(result.unwrap().state, State::Pending);
        } else {
            assert_eq!(result.unwrap_err().code, Code::PayloadTooLarge);
        }
    }
    assert!(store.active_bytes <= MAX_ACTIVE_BYTES);
    assert!(store.recent_bytes <= MAX_RECENT_BYTES);
}

#[test]
fn repeated_status_and_gesture_refresh_only_assess_live_proposals_at_a_new_revision() {
    struct Counter(Arc<AtomicUsize>);
    impl SpatialQueryProvider for Counter {
        fn support(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            self.0.fetch_add(1, Ordering::Relaxed);
            SpatialQueryResult::Clear
        }
        fn overlap(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            SpatialQueryResult::Clear
        }
        fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            SpatialQueryResult::Clear
        }
    }
    let (mut session, entity) = session();
    let queries = Arc::new(AtomicUsize::new(0));
    let mut store = ProposalStore::new(Counter(Arc::clone(&queries)));
    let cut = store.observe(&session);
    for id in ["retired", "pending"] {
        store
            .submit(draft(&cut, entity, id), Some(&session))
            .unwrap();
    }
    store.finish("retired", State::Rejected).unwrap();
    let original = queries.load(Ordering::Relaxed);
    assert_eq!(original, 2);
    for _ in 0..5 {
        store.refresh_document(&session);
        assert_eq!(
            store.status("pending", Some(&session)).unwrap().state,
            State::Pending
        );
    }
    assert_eq!(queries.load(Ordering::Relaxed), original);
    let lease = session.begin_gizmo_gesture([entity]).unwrap();
    store.refresh_document(&session);
    assert_eq!(
        store.status("pending", Some(&session)).unwrap().state,
        State::DeferredByLease
    );
    assert!(session.cancel_gesture(lease.gesture()));
    store.refresh_document(&session);
    assert_eq!(
        store.status("pending", Some(&session)).unwrap().state,
        State::Pending
    );
    assert_eq!(queries.load(Ordering::Relaxed), original + 1);
}

#[test]
fn implicit_order_reads_include_the_parent_and_transform_writes_validate_domains() {
    use nara_scene::spatial::{OriginExempt, RenderOrder2d};
    let (seed, parent) = session();
    let child = "eacc9233-14de-434b-b8ba-96a74e659711".parse().unwrap();
    let mut doc = seed.document().scene().clone();
    let mut row = SceneEntity::new(child, "Child");
    row.parent = Some(parent);
    row.set(&RenderOrder2d {
        sub_order: 0.25,
        ..Default::default()
    })
    .unwrap();
    row.set(&OriginExempt).unwrap();
    doc.entities[0].components.clear();
    doc.entities[0]
        .set(&RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        })
        .unwrap();
    doc.entities.push(row);
    let registry = EditorRegistry::new(
        nara_scene::authoring::builtin_component_schemas().unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut session = EditorSession::new(EditorDocument::new(doc).unwrap(), registry);
    let mut store = ProposalStore::default();
    let cut = store.observe(&session);
    let pose = draft(&cut, parent, "invalid-domain");
    let writes = operations::lower(&session, &[&pose.ops[0]]).unwrap();
    assert!(matches!(
        session.apply(writes[0].1.clone()),
        Err(EditorError::OriginDomainConflict(_))
    ));
    let rejected = store.submit(pose, Some(&session)).unwrap();
    assert_eq!(rejected.state, State::Conflict);
    assert!(rejected.diffs.is_empty());
    let mut proposal = draft(&cut, child, "depth");
    proposal.spatial_read_revs.clear();
    proposal.ops = vec![ProposalOpWire::SetField {
        entity: child,
        component: "nara.RenderOrder2d".into(),
        field_path: "sub_order".into(),
        value_ron: "0.75".into(),
    }];
    assert_eq!(
        store
            .submit(proposal.clone(), Some(&session))
            .unwrap()
            .state,
        State::Pending
    );
    let ops = [&proposal.ops[0]];
    let empty = BTreeSet::new();
    let implicit = derived_reads(&cut, &ops, &empty);
    assert!(implicit.contains(&parent));
    session
        .apply(EditorCommand::SetField {
            entities: vec![parent],
            component: nara_reflect::ComponentTypeId::new("nara.RenderOrder2d"),
            path: "sub_order".parse().unwrap(),
            value: nara_reflect::ComponentValue::f64(2.25).unwrap(),
        })
        .unwrap();
    assert_eq!(
        store.status("depth", Some(&session)).unwrap().state,
        State::Stale
    );
    assert!(
        check_reads(
            &proposal,
            &session.authoring_snapshot(),
            Some(&cut),
            &BTreeSet::from([child]),
            &ops,
            &empty,
            implicit
        )
        .contains(&parent)
    );
}

#[test]
fn local_review_prepares_geometry_once_for_all_changed_entities() {
    use super::super::query::SCENE_PREPARATIONS;
    use nara_scene::components::Collider3dSource;
    let registry = EditorRegistry::new(
        [
            Transform::type_schema().unwrap(),
            Collider3dSource::type_schema().unwrap(),
        ],
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let before = SceneDocument::new("13299ef7-45b8-46c8-9c5e-0afe10539ae2".parse().unwrap());
    let mut proposed = before.clone();
    for (id, y) in [
        ("eacc9233-14de-434b-b8ba-96a74e659710", 0.0),
        ("eacc9233-14de-434b-b8ba-96a74e659711", 2.0),
    ] {
        let mut row = SceneEntity::new(id.parse().unwrap(), "Box");
        row.set(&Transform::from_translation(Vec3::Y * y)).unwrap();
        row.set(&Collider3dSource {
            shape: "cuboid".into(),
            half_extents: Vec3::ONE,
            ..Default::default()
        })
        .unwrap();
        proposed.entities.push(row);
    }
    let snapshot = |scene: &SceneDocument| {
        AuthoringSpatialSnapshot::from_document_without_prefabs(scene.id, scene, registry.catalog())
    };
    let store = ProposalStore::default();
    let start = SCENE_PREPARATIONS.get();
    for iteration in 1..=2 {
        let mut status = ProposalStatus::new("stack", before.id);
        let _ = status.review_spatial(
            &store.query,
            &snapshot(&before),
            &snapshot(&proposed),
            &before,
            &proposed,
            None,
        );
        assert_eq!(status.placement_checks.len(), 2);
        assert_eq!(
            status.placement_checks[1].support,
            SpatialQueryResult::Clear
        );
        assert_eq!(
            status.placement_checks[1].overlap,
            SpatialQueryResult::Clear
        );
        assert_eq!(SCENE_PREPARATIONS.get(), start + iteration);
    }
}
