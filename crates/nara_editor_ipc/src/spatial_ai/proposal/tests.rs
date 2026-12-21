use std::sync::atomic::{AtomicUsize, Ordering};

use nara_core::{Quat, Vec3};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{authoring::SceneDocument, spatial::Transform3d};

use super::*;
use nara_editor_core::{EditorDocument, EditorRegistry};

fn session() -> (EditorSession, EntityUuid) {
    let mut document = SceneDocument::new("13299ef7-45b8-46c8-9c5e-0afe10539ae2".parse().unwrap());
    let id = "eacc9233-14de-434b-b8ba-96a74e659710".parse().unwrap();
    let mut entity = SceneEntity::new(id, "Root");
    entity.set(&Transform3d::IDENTITY).unwrap();
    document.entities.push(entity);
    (
        EditorSession::new(
            EditorDocument::new(document).unwrap(),
            EditorRegistry::new(
                [Transform3d::type_schema().unwrap()],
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
        ops: vec![ProposalOpWire::SetTransform3d {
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
