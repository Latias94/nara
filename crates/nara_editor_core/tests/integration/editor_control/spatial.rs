use super::*;

#[test]
fn parent_motion_stales_spatial_read_and_invalidates_badges_for_the_old_cut() {
    let (mut workspace, document) = workspace();
    let before = workspace.authoring_snapshot(document).unwrap();
    let mut proposal = wire(
        &before,
        "child",
        &[entity(2)],
        vec![transform(entity(2), Vec3::Y)],
    );
    proposal.spatial_read_revs = before.spatial_read_revs([entity(2)]);
    proposal.verify_badges = Some(VerifyBadgesWire {
        verified_scene_rev: Some(before.base_scene_rev.clone()),
        navmesh_reachable: Some(true),
        ..VerifyBadgesWire::default()
    });
    assert_eq!(
        workspace.submit_proposal(proposal).unwrap().state,
        State::Pending
    );
    workspace
        .apply(document, transform_edit(entity(1), Vec3::X))
        .unwrap();
    let status = workspace.proposal_status("child").unwrap();
    assert_eq!(status.state, State::Stale);
    assert!(status.conflict_entities.contains(&entity(1)));
    assert!(status.verify_badges.is_none());
    workspace.undo(document).unwrap();
    let status = workspace.proposal_status("child").unwrap();
    assert_eq!(status.state, State::Stale);
    assert!(status.verify_badges.is_none());
    let mut replacement = wire(
        &before,
        "child-after-undo",
        &[entity(2)],
        vec![transform(entity(2), Vec3::Y)],
    );
    replacement.spatial_read_revs = before.spatial_read_revs([entity(2)]);
    assert_eq!(
        workspace.submit_proposal(replacement).unwrap().state,
        State::Pending
    );
}

struct OverlapProvider;

impl SpatialQueryProvider for OverlapProvider {
    fn support(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        assert!(placement.proposed.entity(placement.entity.entity).is_some());
        SpatialQueryResult::Clear
    }
    fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
        if placement
            .entity
            .world_affine
            .is_some_and(|pose| pose.translation.x > 2.0)
        {
            SpatialQueryResult::Conflict {
                detail: "penetrates ground fixture".into(),
            }
        } else {
            SpatialQueryResult::Clear
        }
    }
    fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no navmesh for fixture".into(),
        }
    }
}

#[test]
fn spatial_provider_can_block_an_accept_and_schema_errors_are_atomic() {
    let (mut workspace, document) = open(
        ProposalWorkspace::with_spatial_queries(OverlapProvider),
        source(),
    );
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let before = canonical(&workspace, document);
    let draft = wire(
        &snapshot,
        "collides",
        &[entity(1)],
        vec![transform(entity(1), Vec3::X * 3.0)],
    );
    let status = workspace.submit_proposal(draft).unwrap();
    assert_eq!(status.state, State::Conflict);
    assert!(status.conflict_entities.contains(&entity(1)));
    assert!(workspace.decide_proposal(accept("collides")).is_err());
    assert_eq!(
        workspace
            .decide_proposal(Decision::Reject {
                proposal_id: "collides".into()
            })
            .unwrap()
            .status
            .state,
        State::Rejected
    );
    let invalid = wire(
        &snapshot,
        "invalid",
        &[entity(1)],
        vec![
            transform(entity(1), Vec3::X),
            field_op(entity(1), "gain", "\"wrong type\""),
        ],
    );
    assert_eq!(
        workspace.submit_proposal(invalid).unwrap().state,
        State::Conflict
    );
    assert_eq!(
        workspace
            .decide_proposal(accept("invalid"))
            .unwrap_err()
            .code,
        Code::InvalidRequest
    );
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.session(document).unwrap().can_undo());
}

#[test]
fn promotion_defers_incoming_edits_and_reassesses_on_commit_and_cancel() {
    for commit in [false, true] {
        let (mut workspace, document) = workspace();
        let mut host = Host::new();
        let before = canonical(&workspace, document);
        let snapshot = workspace.authoring_snapshot(document).unwrap();
        let promoted = wire(
            &snapshot,
            "promote",
            &[entity(1)],
            vec![transform(entity(1), Vec3::X)],
        );
        host.submit(&mut workspace, promoted);
        let review = workspace
            .decide_proposal(Decision::PromoteToGizmo {
                proposal_id: "promote".into(),
                entity: entity(1),
            })
            .unwrap();
        let lease = review.gizmo_lease.unwrap();
        assert_eq!(
            workspace
                .authoring_snapshot(document)
                .unwrap()
                .entity(entity(1))
                .unwrap()
                .local_transform
                .unwrap()
                .translation,
            Vec3::X
        );
        assert_eq!(review.status.state, State::DeferredByLease);
        assert!(
            workspace
                .apply_gesture(
                    document,
                    lease.gesture(),
                    transform_edit(entity(3), Vec3::Z)
                )
                .is_err()
        );
        let incoming = wire(
            &snapshot,
            "incoming",
            &[entity(1)],
            vec![transform(entity(1), Vec3::Y)],
        );
        assert!(matches!(
            host.submit(&mut workspace, incoming),
            Response::ProposalStatus {
                state: State::DeferredByLease,
                ..
            }
        ));
        workspace
            .apply_gesture(
                document,
                lease.gesture(),
                transform_edit(entity(1), Vec3::Z),
            )
            .unwrap();
        let during = canonical(&workspace, document);
        if commit {
            assert!(workspace.end_gesture(document, lease.gesture()).unwrap());
            let status = workspace.proposal_status("promote").unwrap();
            assert_eq!(status.state, State::Accepted);
            assert!(status.diffs.is_empty());
            assert!(status.placement_checks.is_empty());
            assert_eq!(
                workspace
                    .authoring_snapshot(document)
                    .unwrap()
                    .entity(entity(1))
                    .unwrap()
                    .local_transform
                    .unwrap()
                    .translation,
                Vec3::Z
            );
            assert_eq!(
                workspace.proposal_status("incoming").unwrap().state,
                State::Stale
            );
            assert!(workspace.undo(document).unwrap());
            assert_eq!(canonical(&workspace, document), before);
            assert!(!workspace.undo(document).unwrap());
            assert!(workspace.redo(document).unwrap());
            assert_eq!(canonical(&workspace, document), during);
        } else {
            assert!(workspace.cancel_gesture(document, lease.gesture()).unwrap());
            assert_eq!(canonical(&workspace, document), before);
            assert!(!workspace.undo(document).unwrap());
            let status = workspace.proposal_status("incoming").unwrap();
            assert_eq!(status.state, State::Pending);
            assert!(!status.diffs.is_empty());
            assert_eq!(
                workspace.proposal_status("promote").unwrap().state,
                State::Pending
            );
        }
        assert!(!workspace.session(document).unwrap().gesture_active());
    }
}

#[test]
fn live_prefab_snapshot_matches_the_disk_constructor_and_stales_on_override() {
    let schema = registry();
    let catalog = schema.catalog();
    let asset: AssetId = "bd3db44f-72d2-4f37-91d3-abab3a5e3544".parse().unwrap();
    let mut scene = source();
    let instance = entity(4);
    let mut mount = SceneEntity::new(instance, "Mounted");
    mount.prefab = Some(PrefabInstance::new(asset));
    scene.entities.push(mount);
    let mut prefab = SceneDocument::new("4f881ad8-0d82-4b86-b2cd-d33f72b5db67".parse().unwrap());
    let mut root = SceneEntity::new(entity(6), "Prefab Root");
    root.set(&Transform::IDENTITY).unwrap();
    let mut child = SceneEntity::new(entity(7), "Prefab Child");
    child.parent = Some(root.id);
    child.set(&Transform::IDENTITY).unwrap();
    prefab.entities = vec![root, child];
    let expanded = expand_prefabs(&scene, catalog, |_| Ok::<_, &str>(prefab.clone())).unwrap();
    let target = expanded.resolve_target(instance, &[entity(7)]).unwrap().id;
    let disk =
        AuthoringSpatialSnapshot::from_expanded_with_source(scene.id, &expanded, &scene, catalog);
    let mut session = EditorSession::new(EditorDocument::new(scene).unwrap(), schema);
    session
        .set_prefabs(BTreeMap::from([(asset, prefab)]))
        .unwrap();
    assert_eq!(session.authoring_snapshot(), disk);

    let mut workspace = ProposalWorkspace::new();
    let document = workspace.open_scene(session).unwrap();
    let mut draft = wire(
        &disk,
        "prefab child",
        &[target],
        vec![transform(target, Vec3::Y)],
    );
    draft.spatial_read_revs = disk.spatial_read_revs([target]);
    assert_eq!(
        workspace.submit_proposal(draft).unwrap().state,
        State::Pending
    );
    workspace
        .apply(document, transform_edit(instance, Vec3::X))
        .unwrap();
    assert_eq!(
        workspace.proposal_status("prefab child").unwrap().state,
        State::Stale
    );
}

#[test]
fn rebinding_unused_asset_aliases_stales_all_alias_operation_forms_and_badges() {
    let asset_a: AssetId = "b664e653-9f1d-41cb-85c0-b10a92ffdd04".parse().unwrap();
    let asset_b: AssetId = "e76b45e1-00b1-4b1c-8d87-3e278c3a65e3".parse().unwrap();
    let fallback: AssetId = "83bf2171-5e2c-40e2-b908-5d8ffcb8c249".parse().unwrap();
    let component = ComponentTypeId::new("test.AssetLinks");
    let asset_shape = ComponentValueShape::StableAssetRef {
        demand: nara_reflect::AssetReferenceDemand::Immediate,
    };
    let fields = [
        ("main", asset_shape.clone()),
        (
            "others",
            ComponentValueShape::Set {
                item: Box::new(asset_shape),
            },
        ),
    ]
    .map(|(name, shape)| {
        ComponentFieldSchema::required(
            ComponentFieldId::new(name),
            name,
            name.parse().unwrap(),
            shape,
        )
        .with_capabilities(
            ComponentCapability::SCENE_AUTHORING
                .into_iter()
                .chain([ComponentCapability::AssetRef]),
        )
    });
    let schema = ComponentSchema::new(
        component.clone(),
        "Asset Links",
        ComponentSchemaVersion::ONE,
    )
    .with_capabilities(ComponentCapability::SCENE_AUTHORING)
    .with_fields(fields);
    let registry = EditorRegistry::new([schema], ComponentSchemaCatalog::default()).unwrap();
    let mut scene = SceneDocument::new(source().id);
    let mut row = SceneEntity::new(entity(1), "Root");
    row.components.insert(
        component.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([
                ("main", ComponentValue::AssetReference(fallback)),
                ("others", ComponentValue::List(Vec::new())),
            ]),
        ),
    );
    scene.entities.push(row);
    scene.assets.insert(
        "resource".into(),
        SceneAssetRecord {
            id: asset_a,
            hint: nara_core::vfs::VfsPath::new("a.mesh").unwrap(),
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alias.scene.ron");
    scene
        .write_with(&path, registry.catalog().components())
        .unwrap();
    let mut workspace = ProposalWorkspace::new();
    let document = workspace
        .open_scene(EditorSession::new(
            EditorDocument::open_with(&path, registry.catalog().components()).unwrap(),
            registry.clone(),
        ))
        .unwrap();
    let shared = workspace.session(document).unwrap().authoring_snapshot();
    let before = workspace.authoring_snapshot(document).unwrap();
    let mut proposals = Vec::new();
    for (id, op) in [
        (
            "set alias",
            Op::SetField {
                entity: entity(1),
                component: component.to_string(),
                field_path: "main".into(),
                value_ron: "\"@resource\"".into(),
            },
        ),
        (
            "patch alias",
            Op::PatchSet {
                entity: entity(1),
                component: component.to_string(),
                field_path: "others".into(),
                add: vec!["@resource".into()],
                remove: Vec::new(),
            },
        ),
        (
            "create with alias",
            Op::CreateEntity {
                entity: entity(10),
                parent: None,
                name: None,
                components_ron: BTreeMap::from([(
                    component.to_string(),
                    "(main:\"@resource\",others:[])".into(),
                )]),
            },
        ),
    ] {
        let mut proposal = wire(&before, id, &[entity(1)], vec![op]);
        proposal.verify_badges = Some(VerifyBadgesWire {
            verified_scene_rev: Some(before.base_scene_rev.clone()),
            ..VerifyBadgesWire::default()
        });
        let status = workspace.submit_proposal(proposal.clone()).unwrap();
        assert_eq!(status.state, State::Pending, "{status:?}");
        assert!(status.verify_badges.is_some());
        proposals.push(proposal);
    }
    let mut headless = proposals[0].clone();
    headless.proposal_id = "headless alias".into();
    headless.base_scene_rev.clone_from(&shared.base_scene_rev);
    headless.verify_badges.as_mut().unwrap().verified_scene_rev =
        Some(shared.base_scene_rev.clone());
    let status = workspace.submit_proposal(headless.clone()).unwrap();
    assert_eq!(status.state, State::Pending);
    assert!(status.verify_badges.is_none());
    proposals.push(headless);
    scene.assets.get_mut("resource").unwrap().id = asset_b;
    scene
        .write_with(&path, registry.catalog().components())
        .unwrap();
    assert!(workspace.reload_document(document).unwrap());
    assert_eq!(
        workspace.session(document).unwrap().authoring_snapshot(),
        shared
    );
    let after = workspace.authoring_snapshot(document).unwrap();
    assert_ne!(before.base_scene_rev, after.base_scene_rev);
    let reloaded = canonical(&workspace, document);

    for proposal in &proposals {
        let id = &proposal.proposal_id;
        let status = workspace.proposal_status(id).unwrap();
        assert_eq!(status.state, State::Stale, "{id}");
        assert!(status.verify_badges.is_none());
        assert_eq!(
            workspace.decide_proposal(accept(id)).unwrap_err().code,
            Code::Conflict
        );
    }
    let mut late = proposals[0].clone();
    late.proposal_id = "old observed alias after reload".into();
    assert_eq!(workspace.submit_proposal(late).unwrap().state, State::Stale);
    let mut late_headless = proposals.last().unwrap().clone();
    late_headless.proposal_id = "ambiguous headless alias after reload".into();
    let status = workspace.submit_proposal(late_headless).unwrap();
    assert_eq!(status.state, State::Stale);
    assert!(status.verify_badges.is_none());
    assert_eq!(canonical(&workspace, document), reloaded);
    let mut fresh = proposals.remove(0);
    fresh.proposal_id = "fresh alias".into();
    fresh.base_scene_rev = after.base_scene_rev;
    assert_eq!(
        workspace.submit_proposal(fresh).unwrap().state,
        State::Pending
    );
    workspace.decide_proposal(accept("fresh alias")).unwrap();
    assert_eq!(
        workspace
            .session(document)
            .unwrap()
            .preview_scene()
            .entities[0]
            .components[&component]
            .value()
            .unwrap()
            .read_path(&"main".parse().unwrap())
            .unwrap(),
        ComponentValue::AssetReference(asset_b)
    );
}

fn mount_prefab(scene_id: &str, asset: AssetId, instance: EntityUuid) -> SceneDocument {
    let mut scene = SceneDocument::new(scene_id.parse().unwrap());
    let mut root = SceneEntity::new(instance, "Mount");
    root.prefab = Some(PrefabInstance::new(asset));
    scene.entities.push(root);
    scene
}

#[test]
fn deleting_prefab_source_children_checks_open_consumer_references_atomically() {
    let asset: AssetId = "bd3db44f-72d2-4f37-91d3-abab3a5e3544".parse().unwrap();
    let mut prefab = source();
    prefab.entities.pop(); // The source itself has no reference to the deleted child.
    let registry = registry();
    let mut consumer = mount_prefab("4f881ad8-0d82-4b86-b2cd-d33f72b5db67", asset, entity(10));
    let expanded = expand_prefabs(&consumer, registry.catalog(), |_| {
        Ok::<_, &str>(prefab.clone())
    })
    .unwrap();
    let target = expanded
        .resolve_target(entity(10), &[entity(2)])
        .unwrap()
        .id;
    let mut observer = SceneEntity::new(entity(11), "Observer");
    observer
        .components
        .insert(component(), properties(Some(target)));
    consumer.entities.push(observer);
    let sibling = mount_prefab("bbb41ac1-0745-4c7c-9f9b-4749cbbeac19", asset, entity(12));
    let mut workspace = ProposalWorkspace::new();
    let source = workspace
        .open_prefab(
            asset,
            EditorSession::new(EditorDocument::new(prefab).unwrap(), registry.clone()),
        )
        .unwrap();
    let (workspace, consumer) = open(workspace, consumer);
    let (mut workspace, sibling) = open(workspace, sibling);
    workspace
        .apply(
            consumer,
            EditorCommand::Rename {
                entity: entity(11),
                name: "Older edit".into(),
            },
        )
        .unwrap();
    assert!(workspace.undo(consumer).unwrap());
    let before = [source, consumer, sibling].map(|id| {
        (
            id,
            workspace.session(id).unwrap().revision(),
            workspace.session(id).unwrap().preview_scene().clone(),
        )
    });
    let cut = workspace.authoring_snapshot(source).unwrap();
    let proposal = wire(
        &cut,
        "remove source child",
        &[entity(2)],
        vec![Op::DeleteEntity { entity: entity(2) }],
    );
    assert_eq!(
        workspace.submit_proposal(proposal).unwrap().state,
        State::Pending
    );
    assert_eq!(
        workspace
            .decide_proposal(accept("remove source child"))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    let status = workspace.proposal_status("remove source child").unwrap();
    assert_eq!(status.state, State::Conflict);
    assert!(status.conflict_entities.contains(&target));
    for (id, revision, preview) in before {
        let tab = workspace.session(id).unwrap();
        assert_eq!(tab.revision(), revision);
        assert_eq!(tab.preview_scene(), &preview);
        assert!(!tab.can_undo());
        assert_eq!(tab.can_redo(), id == consumer);
    }
    workspace.close_document(consumer).unwrap();
    assert_eq!(
        workspace
            .proposal_status("remove source child")
            .unwrap()
            .state,
        State::Pending
    );
    assert_eq!(
        workspace
            .decide_proposal(accept("remove source child"))
            .unwrap()
            .status
            .state,
        State::Accepted
    );
    assert!(workspace.session(source).unwrap().can_undo());
}

#[test]
fn promoted_gizmo_gesture_must_clear_the_final_pose_before_commit() {
    let mut scene = source();
    let original_pose = 3.0 * Vec3::X;
    scene.entities[0]
        .set(&Transform {
            translation: original_pose,
            ..Transform::IDENTITY
        })
        .unwrap();
    let (mut workspace, document) = open(
        ProposalWorkspace::with_spatial_queries(OverlapProvider),
        scene,
    );
    let before = canonical(&workspace, document);
    let cut = workspace.authoring_snapshot(document).unwrap();
    workspace
        .submit_proposal(wire(
            &cut,
            "placement",
            &[entity(1)],
            vec![transform(entity(1), Vec3::X)],
        ))
        .unwrap();
    let lease = workspace
        .decide_proposal(Decision::PromoteToGizmo {
            proposal_id: "placement".into(),
            entity: entity(1),
        })
        .unwrap()
        .gizmo_lease
        .unwrap();
    workspace
        .apply_gesture(
            document,
            lease.gesture(),
            transform_edit(entity(1), 4.0 * Vec3::X),
        )
        .unwrap();
    assert!(matches!(
        workspace.end_gesture(document, lease.gesture()),
        Err(EditorError::GizmoSpatialConflict(_))
    ));
    assert!(
        workspace
            .session(document)
            .unwrap()
            .owns_gesture(lease.gesture())
    );
    assert!(!workspace.session(document).unwrap().can_undo());
    let blocked = workspace.proposal_status("placement").unwrap();
    assert_eq!(blocked.state, State::Conflict);
    assert!(blocked.conflict_entities.contains(&entity(1)));
    workspace
        .apply_gesture(
            document,
            lease.gesture(),
            transform_edit(entity(1), original_pose),
        )
        .unwrap();
    assert!(matches!(
        workspace.end_gesture(document, lease.gesture()),
        Err(EditorError::GizmoSpatialConflict(_))
    ));
    workspace
        .apply_gesture(
            document,
            lease.gesture(),
            transform_edit(entity(1), Vec3::Y),
        )
        .unwrap();
    assert!(workspace.end_gesture(document, lease.gesture()).unwrap());
    assert_eq!(
        workspace.proposal_status("placement").unwrap().state,
        State::Accepted
    );
    assert!(workspace.undo(document).unwrap());
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.undo(document).unwrap());
}

#[test]
fn repeated_bit_and_set_patches_merge_the_net_delta() {
    let (mut workspace, document) = workspace();
    let cut = workspace.authoring_snapshot(document).unwrap();
    let bits = |set_bits, clear_bits| Op::PatchBitmask {
        entity: entity(1),
        component: component().to_string(),
        field_path: "mask".into(),
        set_bits,
        clear_bits,
    };
    let members = |add: &[&str], remove: &[&str]| Op::PatchSet {
        entity: entity(1),
        component: component().to_string(),
        field_path: "tags".into(),
        add: add.iter().map(|key| (*key).to_owned()).collect(),
        remove: remove.iter().map(|key| (*key).to_owned()).collect(),
    };
    let ops = vec![
        bits(vec![0, 2], vec![]),
        members(&["blink"], &["base"]),
        bits(vec![3], vec![0]),
        members(&["base", "draft"], &["blink"]),
    ];
    workspace
        .apply(
            document,
            EditorCommand::Batch(vec![
                edit(entity(1), "mask", ComponentValue::U64(1)),
                edit(entity(1), "tags", tags(&["blink", "human"])),
            ]),
        )
        .unwrap();
    let proposal = wire(&cut, "net deltas", &[entity(1)], ops);
    assert_eq!(
        workspace.submit_proposal(proposal).unwrap().state,
        State::AutoMergeable
    );
    workspace.decide_proposal(accept("net deltas")).unwrap();
    assert_eq!(
        value(&workspace, document, entity(1), "mask"),
        ComponentValue::U64(13)
    );
    assert_eq!(
        value(&workspace, document, entity(1), "tags"),
        tags(&["blink", "draft", "human"])
    );
    let overlap = wire(
        &cut,
        "overlapping net delta",
        &[entity(1)],
        vec![bits(vec![2], vec![]), bits(vec![3], vec![])],
    );
    assert_eq!(
        workspace.submit_proposal(overlap).unwrap().state,
        State::Conflict
    );
}

#[test]
fn collider_resize_checks_placement_at_the_unchanged_world_pose() {
    struct SizeCheck;
    impl SpatialQueryProvider for SizeCheck {
        fn support(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            SpatialQueryResult::Clear
        }
        fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult {
            let id = placement.entity.entity;
            assert_eq!(
                placement.entity.world_affine,
                placement.before.entity(id).unwrap().world_affine
            );
            let row = placement
                .proposed_scene
                .entities
                .iter()
                .find(|row| row.id == id)
                .unwrap();
            let shape: Collider3dSource = row.typed().unwrap().unwrap();
            assert_eq!(shape.radius, 3.0);
            SpatialQueryResult::Conflict {
                detail: "resized collider penetrates fixture".into(),
            }
        }
        fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
            SpatialQueryResult::Unknown {
                reason: "nav geometry is unavailable".into(),
            }
        }
    }

    let mut scene = source();
    scene.entities[0]
        .set(&Collider3dSource {
            shape: "sphere".into(),
            ..Default::default()
        })
        .unwrap();
    let (mut workspace, document) = open(ProposalWorkspace::with_spatial_queries(SizeCheck), scene);
    let before = workspace.authoring_snapshot(document).unwrap();
    let resize = Op::SetField {
        entity: entity(1),
        component: Collider3dSource::COMPONENT_ID.into(),
        field_path: "radius".into(),
        value_ron: "3.0".into(),
    };
    let status = workspace
        .submit_proposal(wire(&before, "resize", &[entity(1)], vec![resize]))
        .unwrap();
    assert_eq!(status.state, State::Conflict);
    assert_eq!(status.placement_checks.len(), 1, "{status:?}");
    assert!(matches!(
        status.placement_checks[0].reachability,
        SpatialQueryResult::Unknown { .. }
    ));
    assert!(workspace.decide_proposal(accept("resize")).is_err());
    assert!(!workspace.session(document).unwrap().can_undo());
}

#[test]
fn dropping_a_promoted_prefab_lease_restores_consumers_and_reassesses_deferred_proposals() {
    let asset: AssetId = "bd3db44f-72d2-4f37-91d3-abab3a5e3544".parse().unwrap();
    let consumer = mount_prefab("4f881ad8-0d82-4b86-b2cd-d33f72b5db67", asset, entity(10));
    let mut workspace = ProposalWorkspace::new();
    let mut definition = source();
    definition.entities.pop();
    let prefab = workspace
        .open_prefab(
            asset,
            EditorSession::new(EditorDocument::new(definition).unwrap(), registry()),
        )
        .unwrap();
    let (mut workspace, consumer) = open(workspace, consumer);
    let before = workspace.session(consumer).unwrap().preview_scene().clone();
    let cut = workspace.authoring_snapshot(prefab).unwrap();
    let consumer_cut = workspace.authoring_snapshot(consumer).unwrap();
    workspace
        .submit_proposal(wire(
            &cut,
            "promoted source",
            &[entity(1)],
            vec![transform(entity(1), Vec3::X)],
        ))
        .unwrap();
    let lease = workspace
        .decide_proposal(Decision::PromoteToGizmo {
            proposal_id: "promoted source".into(),
            entity: entity(1),
        })
        .unwrap()
        .gizmo_lease
        .unwrap();
    let owner = lease.gesture().clone();
    workspace
        .apply_gesture(prefab, &owner, transform_edit(entity(1), Vec3::Z))
        .unwrap();
    assert_ne!(
        workspace.session(consumer).unwrap().preview_scene(),
        &before
    );
    let incoming = wire(
        &cut,
        "after drag",
        &[entity(1)],
        vec![transform(entity(1), Vec3::Y)],
    );
    assert_eq!(
        workspace.submit_proposal(incoming).unwrap().state,
        State::DeferredByLease
    );
    let other = wire(
        &consumer_cut,
        "consumer drag",
        &[entity(10)],
        vec![transform(entity(10), Vec3::Y)],
    );
    assert_eq!(
        workspace.submit_proposal(other).unwrap().state,
        State::DeferredByLease
    );
    drop(lease);

    assert_eq!(
        workspace.proposal_status("after drag").unwrap().state,
        State::Pending
    );
    assert_eq!(
        workspace.proposal_status("consumer drag").unwrap().state,
        State::Pending
    );
    assert_eq!(
        workspace.proposal_status("promoted source").unwrap().state,
        State::Pending
    );
    assert_eq!(
        workspace.session(consumer).unwrap().preview_scene(),
        &before
    );
    assert!(!workspace.session(prefab).unwrap().owns_gesture(&owner));
    assert!(!workspace.undo(prefab).unwrap());
    assert!(!workspace.undo(consumer).unwrap());
}

#[test]
fn standalone_gizmo_cleanup_precedes_the_next_edit() {
    let mut session = EditorSession::new(EditorDocument::new(source()).unwrap(), registry());
    let before = session.document().scene().clone();
    let lease = session.begin_gizmo_gesture([entity(1)]).unwrap();
    session
        .apply_gesture(lease.gesture(), transform_edit(entity(1), Vec3::X))
        .unwrap();
    let last_handle = lease.clone();
    drop(lease);
    assert!(!session.poll_gizmo_lease());
    drop(last_handle);
    session
        .apply(EditorCommand::Rename {
            entity: entity(1),
            name: "After cleanup".into(),
        })
        .unwrap();
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &before);
    assert!(!session.undo().unwrap());
}
