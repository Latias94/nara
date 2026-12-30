use super::*;

fn acquire(client: &str, paths: &[&str], ttl_ms: u64) -> Request {
    Request::AcquireAuthoringLease {
        client_id: client.into(),
        paths: paths.iter().map(|s| s.to_string()).collect(),
        ttl_ms,
    }
}

#[test]
fn authoring_leases_validate_expire_and_release_over_live_ipc() {
    let mut host = Host::new();
    let (mut ws, _) = workspace();
    for req in [
        acquire(" ", &["x"], 1),
        acquire(&"a".repeat(129), &["x"], 1),
        acquire("a", &[], 1),
        acquire("a", &vec!["x"; MAX_AUTHORING_LEASE_PATHS + 1], 1),
    ]
    .into_iter()
    .chain(
        [
            "", "a/../b", "a//b", "./file", "/abs", "C:/x", r"a\b", "NUL",
        ]
        .map(|bad| acquire("a", &["x", bad], 1)),
    ) {
        assert!(matches!(
            host.request(&mut ws, req),
            Response::Error {
                code: Code::InvalidRequest,
                ..
            }
        ));
    }
    let Response::AuthoringLeaseGranted {
        lease_id,
        expires_in_ms,
        paths,
    } = host.request(&mut ws, acquire("a", &["z", "x", "x"], u64::MAX))
    else {
        panic!()
    };
    assert_eq!(paths, ["x", "z"]);
    assert_eq!(expires_in_ms, MAX_AUTHORING_LEASE_TTL_MS);
    let Response::AuthoringLeaseDenied { conflicts } =
        host.request(&mut ws, acquire("b", &["X", "y"], 1000))
    else {
        panic!()
    };
    assert_eq!(conflicts[0].kind, Kind::ActiveWriteLease);
    assert!(matches!(
        host.request(&mut ws, acquire("c", &["y"], 1000)),
        Response::AuthoringLeaseGranted { .. }
    ));
    for released in [true, false] {
        assert_eq!(
            host.request(
                &mut ws,
                Request::ReleaseAuthoringLease {
                    lease_id: lease_id.clone()
                }
            ),
            Response::AuthoringLeaseReleased {
                lease_id: lease_id.clone(),
                released
            }
        );
    }
    let Response::AuthoringLeaseGranted {
        lease_id: short,
        expires_in_ms: 1,
        ..
    } = host.request(&mut ws, acquire("b", &["x"], 0))
    else {
        panic!()
    };
    assert_ne!(short, lease_id);
    let deadline = Instant::now() + Duration::from_millis(1);
    while Instant::now() < deadline {
        thread::yield_now();
    }
    assert!(!host.server.has_active_write_lease("X.META"));
    assert!(matches!(
        host.request(&mut ws, acquire("c", &["x"], 1000)),
        Response::AuthoringLeaseGranted { .. }
    ));
    assert!(matches!(
        host.request(&mut ws, Request::ReleaseAuthoringLease { lease_id: short }),
        Response::AuthoringLeaseReleased {
            released: false,
            ..
        }
    ));
}

#[test]
fn authoring_reports_all_editor_conflicts_in_path_and_kind_order() {
    let mut host = Host::new();
    let (mut ws, id) = workspace();
    let scene = "assets/x.scene.ron";
    let generated = "src/generated/mod.rs";
    host.state.generated_source(generated);
    let Response::AuthoringLeaseDenied { conflicts } =
        host.request(&mut ws, acquire("a", &[generated], 1))
    else {
        panic!()
    };
    assert_eq!(conflicts[0].kind, Kind::GeneratedSourceOpen);
    host.state.dirty_tab(scene, id);
    host.state.inspector_draft(scene, id, "Transform.x");
    host.state.undo_history(scene, id, 3);
    let meta = "assets/x.scene.ron.meta";
    let Response::AuthoringLeaseDenied { conflicts } = host.request(
        &mut ws,
        acquire("b", &[generated, meta, scene, "free"], 1000),
    ) else {
        panic!()
    };
    assert_eq!(
        conflicts
            .iter()
            .map(|c| (c.path.as_str(), c.kind, c.document_id))
            .collect::<Vec<_>>(),
        [
            (scene, Kind::DirtyTab, Some(id)),
            (scene, Kind::InspectorDraft, Some(id)),
            (scene, Kind::UndoHistoryConflict, Some(id)),
            (meta, Kind::DirtyTab, Some(id)),
            (meta, Kind::InspectorDraft, Some(id)),
            (meta, Kind::UndoHistoryConflict, Some(id)),
            (generated, Kind::GeneratedSourceOpen, None)
        ]
    );
    assert!(matches!(
        host.request(&mut ws, acquire("c", &["free"], 1000)),
        Response::AuthoringLeaseGranted { .. }
    ));
}

#[test]
fn legacy_poll_requires_an_authoring_snapshot() {
    let mut host = Host::new();
    let (mut ws, _) = workspace();
    assert!(
        matches!(host.request_with_state(&mut ws, acquire("cli", &["x"], 1000), false),
        Response::Error { code: Code::InvalidRequest, message } if message.contains("snapshot"))
    );
    assert!(!host.server.has_active_write_lease("x"));
}

#[test]
fn companion_leases_are_exclusive_even_for_the_same_client() {
    let mut host = Host::new();
    let (mut ws, _) = workspace();
    let asset = "assets/Hero.png";
    let sidecar = "ASSETS/hero.PNG.META";
    for (held, other) in [(asset, sidecar), (sidecar, asset)] {
        let Response::AuthoringLeaseGranted { lease_id, .. } =
            host.request(&mut ws, acquire("cli", &[held], 60000))
        else {
            panic!()
        };
        assert!(host.server.has_active_write_lease(other));
        for (client, path) in [("cli", held), ("cli", other), ("other", other)] {
            assert!(
                matches!(host.request(&mut ws, acquire(client, &[path], 60000)),
                Response::AuthoringLeaseDenied { conflicts } if conflicts[0].kind == Kind::ActiveWriteLease)
            );
        }
        host.request(&mut ws, Request::ReleaseAuthoringLease { lease_id });
        assert!(!host.server.has_active_write_lease(other));
    }
}

#[test]
fn lease_store_bounds_grants_and_total_paths_and_restores_capacity() {
    for (count, size) in [(128, 1), (8, 256)] {
        let mut host = Host::new();
        let (mut ws, _) = workspace();
        let mut ids = Vec::new();
        for i in 0..count {
            let request = Request::AcquireAuthoringLease {
                client_id: "a".repeat(128),
                paths: (0..size).map(|j| format!("assets/{i}/{j}")).collect(),
                ttl_ms: MAX_AUTHORING_LEASE_TTL_MS,
            };
            let Response::AuthoringLeaseGranted { lease_id, .. } = host.request(&mut ws, request)
            else {
                panic!("batch {i}")
            };
            ids.push(lease_id);
        }
        let extra = || acquire("cli", &["extra"], 1000);
        assert!(matches!(
            host.request(&mut ws, extra()),
            Response::Error {
                code: Code::InvalidRequest,
                ..
            }
        ));
        host.request(
            &mut ws,
            Request::ReleaseAuthoringLease {
                lease_id: ids.pop().unwrap(),
            },
        );
        assert!(matches!(
            host.request(&mut ws, extra()),
            Response::AuthoringLeaseGranted { .. }
        ));
    }
}

#[test]
fn query_prefab_provenance_ipc_supports_compact_detailed_filter_pagination_and_size_cap() {
    use nara_dev_protocol::editor_ipc::{PrefabEdgeKindWire, QueryPrefabProvenanceWire};
    use nara_scene::authoring::{RawRon, prefab::PrefabVariant};

    let base_asset: AssetId = "a1000000-0000-4000-8000-000000000001".parse().unwrap();
    let variant_asset: AssetId = "a1000000-0000-4000-8000-000000000002".parse().unwrap();

    // Base prefab with root + child entity.
    let mut base_doc = SceneDocument::new("b1000000-0000-4000-8000-000000000001".parse().unwrap());
    let mut base_root = SceneEntity::new(entity(10), "BaseRoot");
    base_root.set(&Transform::IDENTITY).unwrap();
    base_root.components.insert(component(), properties(None));
    let mut base_child = SceneEntity::new(entity(11), "BaseChild");
    base_child.parent = Some(entity(10));
    base_child.set(&Transform::IDENTITY).unwrap();
    base_doc.entities = vec![base_root, base_child];

    // Variant prefab overriding `gain = 42`.
    let mut variant_doc =
        SceneDocument::new("b1000000-0000-4000-8000-000000000002".parse().unwrap());
    let mut variant = PrefabVariant::new(base_asset);
    variant.overrides.insert(
        "test.Properties.gain".into(),
        RawRon::from_ron("42").unwrap(),
    );
    variant_doc.variant = Some(variant);

    // Scene mounting the variant and overriding `other = 7`.
    let mut scene_doc = SceneDocument::new("b1000000-0000-4000-8000-000000000003".parse().unwrap());
    let mut mount = SceneEntity::new(entity(20), "SceneMount");
    let mut inst = PrefabInstance::new(variant_asset);
    inst.overrides.insert(
        "test.Properties.other".into(),
        RawRon::from_ron("7").unwrap(),
    );
    mount.prefab = Some(inst);
    scene_doc.entities.push(mount);

    let mut ws = ProposalWorkspace::new();
    let _base_tab = ws
        .open_prefab(
            base_asset,
            EditorSession::new(EditorDocument::new(base_doc).unwrap(), registry()),
        )
        .unwrap();
    let mut var_session = EditorSession::new(EditorDocument::new(variant_doc).unwrap(), registry());
    var_session
        .set_prefabs(ws.session(_base_tab).unwrap().prefab_sources().clone())
        .unwrap();
    let _var_tab = ws.open_prefab(variant_asset, var_session).unwrap();
    let scene_tab = ws
        .open_scene(EditorSession::new(
            EditorDocument::new(scene_doc).unwrap(),
            registry(),
        ))
        .unwrap();

    let mut host = Host::new();

    // 1. Compact query (`include_field_provenance: false`) returns chains + override counts, no field detail.
    let Response::PrefabProvenance { reply } = host.request(
        &mut ws,
        Request::QueryPrefabProvenance {
            query: QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: None,
                component: None,
                include_field_provenance: false,
                cursor: 0,
                limit: Some(16),
                max_bytes: None,
            },
        },
    ) else {
        panic!("expected PrefabProvenance reply");
    };
    assert_eq!(reply.document_id, scene_tab);
    assert!(!reply.truncated);
    assert_eq!(reply.next_cursor, None);
    assert_eq!(reply.total_entities, 2);
    assert_eq!(reply.entities.len(), 2);
    assert!(
        reply.prefab_chains.iter().any(|chain| {
            chain.iter().any(|edge| {
                edge.from == variant_asset
                    && edge.to == base_asset
                    && edge.kind == PrefabEdgeKindWire::Variant
            })
        }),
        "expected variant edge in chains: {:?}",
        reply.prefab_chains
    );
    let mount_entry = reply
        .entities
        .iter()
        .find(|e| e.entity == entity(20))
        .unwrap();
    assert!(mount_entry.prefab_chain_id.is_some());
    assert!(mount_entry.override_count >= 1);
    assert!(mount_entry.field_provenance.is_empty());

    // 2. Detailed query with component filter returns exact field provenance for `test.Properties`.
    let Response::PrefabProvenance { reply: detailed } = host.request(
        &mut ws,
        Request::QueryPrefabProvenance {
            query: QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: Some(entity(20)),
                component: Some(component().to_string()),
                include_field_provenance: true,
                cursor: 0,
                limit: Some(16),
                max_bytes: None,
            },
        },
    ) else {
        panic!("expected detailed PrefabProvenance reply");
    };
    assert_eq!(detailed.entities.len(), 1);
    let detail_entry = &detailed.entities[0];
    assert!(
        detail_entry
            .field_provenance
            .contains_key(component().as_str())
    );
    assert_eq!(detail_entry.field_provenance.len(), 1);
    assert!(
        !detail_entry.field_provenance[component().as_str()]
            .fields
            .is_empty()
    );

    // 3. Pagination (`limit: 1`) deterministically walks all 2 entities via `next_cursor`.
    let Response::PrefabProvenance { reply: page1 } = host.request(
        &mut ws,
        Request::QueryPrefabProvenance {
            query: QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: None,
                component: None,
                include_field_provenance: false,
                cursor: 0,
                limit: Some(1),
                max_bytes: None,
            },
        },
    ) else {
        panic!("expected page 1");
    };
    assert_eq!(page1.entities.len(), 1);
    assert!(page1.truncated);
    let cursor = page1.next_cursor.expect("page 1 must provide next_cursor");
    let Response::PrefabProvenance { reply: page2 } = host.request(
        &mut ws,
        Request::QueryPrefabProvenance {
            query: QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: None,
                component: None,
                include_field_provenance: false,
                cursor,
                limit: Some(1),
                max_bytes: None,
            },
        },
    ) else {
        panic!("expected page 2");
    };
    assert_eq!(page2.entities.len(), 1);
    assert_ne!(page1.entities[0].entity, page2.entities[0].entity);
    assert_eq!(page2.next_cursor, None);
    assert!(!page2.truncated);

    // 4. Invalid `max_bytes` (< 256) returns `InvalidRequest`, and a tight `max_bytes` enforces truncation/cap!
    let invalid = host.request(
        &mut ws,
        Request::QueryPrefabProvenance {
            query: QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: None,
                component: None,
                include_field_provenance: true,
                cursor: 0,
                limit: Some(16),
                max_bytes: Some(64),
            },
        },
    );
    assert!(
        matches!(
            invalid,
            Response::Error {
                code: Code::InvalidRequest,
                ..
            }
        ),
        "expected InvalidRequest for max_bytes < 256, got {invalid:?}"
    );
    let tight = host.request(
        &mut ws,
        Request::QueryPrefabProvenance {
            query: QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: None,
                component: None,
                include_field_provenance: true,
                cursor: 0,
                limit: Some(16),
                max_bytes: Some(300),
            },
        },
    );
    assert!(
        matches!(
            tight,
            Response::Error {
                code: Code::PayloadTooLarge,
                ..
            } | Response::PrefabProvenance {
                reply: nara_dev_protocol::editor_ipc::PrefabProvenanceReplyWire {
                    truncated: true,
                    ..
                }
            }
        ),
        "expected PayloadTooLarge or truncated reply for tight max_bytes, got {tight:?}"
    );
}

#[test]
fn only_converged_proposals_can_be_accepted_without_an_undo_step() {
    let (mut workspace, document) = workspace();
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let target = entity(1);
    for (id, value) in [("ineffective", "1"), ("converged", "7")] {
        workspace
            .submit_proposal(wire(
                &snapshot,
                id,
                &[target],
                vec![field_op(target, "gain", value)],
            ))
            .unwrap();
    }
    assert_eq!(
        workspace
            .decide_proposal(accept("ineffective"))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_eq!(
        workspace.proposal_status("ineffective").unwrap().state,
        State::Pending
    );
    assert!(!workspace.session(document).unwrap().can_undo());
    workspace
        .apply(document, edit(target, "gain", ComponentValue::U64(7)))
        .unwrap();
    // The proposal still requests the original value. A user's new value
    // makes that request a no-op relative to base, not a satisfied target.
    assert_eq!(
        workspace
            .decide_proposal(accept("ineffective"))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_ne!(
        workspace.proposal_status("ineffective").unwrap().state,
        State::Accepted
    );
    assert_eq!(
        workspace
            .decide_proposal(accept("converged"))
            .unwrap()
            .status
            .state,
        State::Accepted
    );
    assert!(workspace.undo(document).unwrap());
    assert!(!workspace.undo(document).unwrap());
    assert_eq!(
        workspace.session(document).unwrap().document().scene(),
        &source()
    );
}

#[test]
fn promoted_gesture_revalidates_references_after_the_initial_preview() {
    let (mut workspace, document) = workspace();
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let target = entity(1);
    workspace
        .submit_proposal(wire(
            &snapshot,
            "drag",
            &[target],
            vec![transform(target, Vec3::X)],
        ))
        .unwrap();
    let lease = workspace
        .decide_proposal(Decision::PromoteToGizmo {
            proposal_id: "drag".into(),
            entity: target,
        })
        .unwrap()
        .gizmo_lease
        .unwrap();
    workspace
        .apply_gesture(
            document,
            lease.gesture(),
            edit(target, "link", ComponentValue::EntityReference(entity(99))),
        )
        .unwrap();
    assert!(
        matches!(workspace.end_gesture(document, lease.gesture()), Err(EditorError::DanglingConsumerReferences { entities, .. }) if entities.contains(&entity(99)))
    );
    assert!(workspace.cancel_gesture(document, lease.gesture()).unwrap());
    assert_eq!(
        workspace.proposal_status("drag").unwrap().state,
        State::Pending
    );
    assert_eq!(
        workspace.session(document).unwrap().document().scene(),
        &source()
    );
    assert!(!workspace.undo(document).unwrap());
}

#[test]
fn acceptance_requires_an_idle_scene_and_rechecks_after_ordinary_preview_rollback() {
    let (mut workspace, document) = workspace();
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let target = entity(1);
    workspace
        .submit_proposal(wire(
            &snapshot,
            "idle",
            &[target],
            vec![field_op(target, "gain", "7")],
        ))
        .unwrap();
    let owner = workspace.begin_gesture(document).unwrap();
    workspace
        .apply_gesture(
            document,
            &owner,
            edit(target, "gain", ComponentValue::U64(7)),
        )
        .unwrap();
    assert_eq!(
        workspace.decide_proposal(accept("idle")).unwrap_err().code,
        Code::Conflict
    );
    drop(owner);
    assert_eq!(
        workspace
            .decide_proposal(accept("idle"))
            .unwrap()
            .status
            .state,
        State::Accepted
    );
    assert!(workspace.undo(document).unwrap());
    assert!(!workspace.undo(document).unwrap());
}

#[test]
fn a_spatial_review_cannot_commit_against_a_disappearing_obstacle_preview() {
    use std::sync::{Arc, Mutex};
    struct Obstacle(Arc<Mutex<Option<nara_editor_core::EditorGesture>>>);
    impl SpatialQueryProvider for Obstacle {
        fn support(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            SpatialQueryResult::Clear
        }
        fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            SpatialQueryResult::Clear
        }
        fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
            self.0.lock().unwrap().take();
            let obstacle = placement
                .proposed
                .entity(entity(3))
                .unwrap()
                .world_affine
                .unwrap();
            if obstacle.translation == placement.entity.world_affine.unwrap().translation {
                SpatialQueryResult::Conflict {
                    detail: "obstacle".into(),
                }
            } else {
                SpatialQueryResult::Clear
            }
        }
    }
    let token = Arc::new(Mutex::new(None));
    let mut scene = source();
    scene.entities[2]
        .set(&Transform::from_translation(Vec3::X))
        .unwrap();
    let (mut workspace, document) = open(
        ProposalWorkspace::with_spatial_queries(Obstacle(token.clone())),
        scene,
    );
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let before = canonical(&workspace, document);
    let proposal = wire(
        &snapshot,
        "obstacle",
        &[entity(2)],
        vec![transform(entity(2), Vec3::X)],
    );
    assert_eq!(
        workspace.submit_proposal(proposal).unwrap().state,
        State::Conflict
    );
    let owner = workspace.begin_gesture(document).unwrap();
    workspace
        .apply_gesture(document, &owner, transform_edit(entity(3), Vec3::Y))
        .unwrap();
    *token.lock().unwrap() = Some(owner);
    assert_eq!(
        workspace
            .decide_proposal(accept("obstacle"))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    // The provider must never see a working preview during acceptance.
    assert!(token.lock().unwrap().take().is_some());
    assert_eq!(
        workspace
            .decide_proposal(accept("obstacle"))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.undo(document).unwrap());
}
