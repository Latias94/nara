#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use nara_core::{
    AssetId, DocumentId, EntityUuid, Quat, Vec3,
    editor_ipc::{
        EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorControlRequest as Request,
        EditorControlResponse as Response, EditorIpcErrorCode as Code,
        ProposalDecisionWire as Decision, ProposalOpWire as Op, ProposalStateWire as State,
        SubmitProposalWire, VerifyBadgesWire,
    },
};
use nara_editor_core::{
    EditorCommand, EditorDocument, EditorRegistry, EditorSession, PrefabApplyWorkspace,
    editor_ipc::{EditorControlClient, EditorControlServer},
    spatial_ai::{PlacementQuery, SpatialQueryProvider, SpatialQueryResult},
};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind, ComponentValueShape, Schema,
};
use nara_scene::{
    authoring::{
        AuthoringSpatialSnapshot, PrefabInstance, SceneComponent, SceneDocument, SceneEntity,
        prefab::expand_prefabs,
    },
    spatial::Transform3d,
};

fn entity(index: u64) -> EntityUuid {
    format!("68ae151d-b7ef-43da-bb4c-{index:012x}")
        .parse()
        .unwrap()
}

fn component() -> ComponentTypeId {
    ComponentTypeId::new("test.Properties")
}

fn registry() -> EditorRegistry {
    let fields = [
        ("gain", ComponentValueShape::scalar(ComponentValueKind::U64)),
        (
            "other",
            ComponentValueShape::scalar(ComponentValueKind::U64),
        ),
        ("mask", ComponentValueShape::bitmask(8)),
        (
            "tags",
            ComponentValueShape::Set {
                item: Box::new(ComponentValueShape::scalar(ComponentValueKind::String)),
            },
        ),
        (
            "link",
            ComponentValueShape::Optional {
                value: Box::new(ComponentValueShape::EntityRef),
            },
        ),
    ]
    .map(|(name, shape)| {
        let mut capabilities = ComponentCapability::SCENE_AUTHORING.to_vec();
        if name == "link" {
            capabilities.push(ComponentCapability::EntityRef);
        }
        ComponentFieldSchema::required(
            ComponentFieldId::new(name),
            name,
            name.parse().unwrap(),
            shape,
        )
        .with_capabilities(capabilities)
    });
    EditorRegistry::new(
        [
            Transform3d::type_schema().unwrap(),
            ComponentSchema::new(component(), "Properties", ComponentSchemaVersion::ONE)
                .with_capabilities(ComponentCapability::SCENE_AUTHORING)
                .with_fields(fields),
        ],
        ComponentSchemaCatalog::default(),
    )
    .unwrap()
}

fn properties(link: Option<EntityUuid>) -> SceneComponent {
    SceneComponent::known(
        ComponentSchemaVersion::ONE,
        ComponentValue::map([
            ("gain", ComponentValue::U64(1)),
            ("other", ComponentValue::U64(0)),
            ("mask", ComponentValue::U64(0)),
            ("tags", tags(&["base"])),
            (
                "link",
                link.map_or(ComponentValue::Null, ComponentValue::EntityReference),
            ),
        ]),
    )
}

fn tags(keys: &[&str]) -> ComponentValue {
    ComponentValue::List(
        keys.iter()
            .map(|key| ComponentValue::String((*key).into()))
            .collect(),
    )
}

fn source() -> SceneDocument {
    let mut scene = SceneDocument::new("e758d936-79b6-4bb5-97a1-a1497b6725ca".parse().unwrap());
    let mut root = SceneEntity::new(entity(1), "Root");
    root.set(&Transform3d::IDENTITY).unwrap();
    root.components.insert(component(), properties(None));
    let mut child = SceneEntity::new(entity(2), "Child");
    child.parent = Some(root.id);
    child.set(&Transform3d::IDENTITY).unwrap();
    let mut observer = SceneEntity::new(entity(3), "Observer");
    observer
        .components
        .insert(component(), properties(Some(child.id)));
    scene.entities = vec![root, child, observer];
    scene
}

fn workspace() -> (PrefabApplyWorkspace, DocumentId) {
    open(PrefabApplyWorkspace::new(), source())
}

fn open(
    mut workspace: PrefabApplyWorkspace,
    scene: SceneDocument,
) -> (PrefabApplyWorkspace, DocumentId) {
    let document = workspace
        .open_scene(EditorSession::new(
            EditorDocument::new(scene).unwrap(),
            registry(),
        ))
        .unwrap();
    (workspace, document)
}

fn wire(
    snapshot: &AuthoringSpatialSnapshot,
    id: &str,
    writes: &[EntityUuid],
    ops: Vec<Op>,
) -> SubmitProposalWire {
    SubmitProposalWire {
        proposal_id: id.into(),
        document_id: snapshot.document_id,
        base_scene_rev: snapshot.base_scene_rev.clone(),
        expected_entity_revs: snapshot.expected_entity_revs(writes.iter().copied()),
        spatial_read_revs: BTreeMap::new(),
        ops,
        verify_badges: None,
        summary: None,
    }
}

fn field_op(target: EntityUuid, field: &str, value_ron: &str) -> Op {
    Op::SetField {
        entity: target,
        component: component().to_string(),
        field_path: field.into(),
        value_ron: value_ron.into(),
    }
}

fn edit(target: EntityUuid, field: &str, value: ComponentValue) -> EditorCommand {
    EditorCommand::SetField {
        entities: vec![target],
        component: component(),
        path: field.parse().unwrap(),
        value,
    }
}

fn transform(target: EntityUuid, position: Vec3) -> Op {
    Op::SetTransform3d {
        entity: target,
        translation: position,
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
    }
}

fn transform_edit(target: EntityUuid, position: Vec3) -> EditorCommand {
    EditorCommand::SetComponent {
        entities: vec![target],
        component: ComponentTypeId::new(Transform3d::COMPONENT_ID),
        value: SceneComponent::known(
            ComponentSchemaVersion::ONE,
            Transform3d::from_translation(position)
                .encode_component()
                .unwrap(),
        ),
    }
}

fn create(target: EntityUuid, parent: Option<EntityUuid>) -> Op {
    Op::CreateEntity {
        entity: target,
        parent,
        name: Some("Proposed".into()),
        components_ron: BTreeMap::new(),
    }
}

fn accept(id: &str) -> Decision {
    Decision::AcceptAll {
        proposal_id: id.into(),
    }
}

fn subset(id: &str, entities: &[EntityUuid]) -> Decision {
    Decision::AcceptSubset {
        proposal_id: id.into(),
        accepted_entities: entities.to_vec(),
    }
}

fn canonical(workspace: &PrefabApplyWorkspace, document: DocumentId) -> String {
    let session = workspace.session(document).unwrap();
    session
        .document()
        .scene()
        .to_ron_with(session.registry().catalog().components())
        .unwrap()
}

fn value(
    workspace: &PrefabApplyWorkspace,
    document: DocumentId,
    target: EntityUuid,
    field: &str,
) -> ComponentValue {
    workspace
        .session(document)
        .unwrap()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == target)
        .unwrap()
        .components[&component()]
        .value()
        .unwrap()
        .read_path(&field.parse().unwrap())
        .unwrap()
}

struct Host {
    server: EditorControlServer,
    runtime: tempfile::TempDir,
    workspace_root: PathBuf,
}

impl Host {
    fn new() -> Self {
        let runtime = tempfile::tempdir().unwrap();
        let workspace_root = runtime.path().join("project");
        std::fs::create_dir(&workspace_root).unwrap();
        let server = EditorControlServer::bind(runtime.path(), &workspace_root, 13).unwrap();
        Self {
            server,
            runtime,
            workspace_root,
        }
    }

    fn request(&mut self, workspace: &mut PrefabApplyWorkspace, request: Request) -> Response {
        let runtime = self.runtime.path().to_owned();
        let root = self.workspace_root.clone();
        let (send, recv) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let result = EditorControlClient::connect(&runtime, &root).and_then(|mut client| {
                client.request(EditorControlEnvelope {
                    request_id: 42,
                    request,
                })
            });
            let _ = send.send(result);
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        let reply = loop {
            self.server.poll(workspace, None);
            if let Ok(reply) = recv.try_recv() {
                break reply.unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "editor control request timed out"
            );
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(reply.request_id, 42);
        reply.response
    }

    fn submit(
        &mut self,
        workspace: &mut PrefabApplyWorkspace,
        proposal: SubmitProposalWire,
    ) -> Response {
        self.request(workspace, Request::SubmitProposal { proposal })
    }
}

#[test]
fn editor_control_proposals_retry_review_and_round_trip_one_undo_step() {
    let (mut workspace, document) = workspace();
    let mut host = Host::new();
    assert_eq!(
        host.request(&mut workspace, Request::Ping),
        Response::Pong {
            boot_epoch: 13,
            protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
        }
    );
    let before = canonical(&workspace, document);
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let mut proposal = wire(
        &snapshot,
        "mix",
        &[entity(1)],
        vec![
            create(entity(4), None),
            transform(entity(1), Vec3::X),
            field_op(entity(1), "gain", "5"),
            Op::PatchBitmask {
                entity: entity(1),
                component: component().to_string(),
                field_path: "mask".into(),
                set_bits: vec![2],
                clear_bits: Vec::new(),
            },
            Op::PatchSet {
                entity: entity(1),
                component: component().to_string(),
                field_path: "tags".into(),
                add: vec!["lit".into()],
                remove: vec!["base".into()],
            },
        ],
    );
    proposal.verify_badges = Some(VerifyBadgesWire {
        verified_scene_rev: Some(snapshot.base_scene_rev),
        floating_count: Some(0),
        ..VerifyBadgesWire::default()
    });
    let pending = host.submit(&mut workspace, proposal.clone());
    assert!(
        matches!(
            pending,
            Response::ProposalStatus {
                state: State::Pending,
                ..
            }
        ),
        "{pending:?}"
    );
    assert_eq!(
        host.request(
            &mut workspace,
            Request::GetProposalStatus {
                proposal_id: "mix".into()
            }
        ),
        pending
    );
    assert_eq!(host.submit(&mut workspace, proposal.clone()), pending);
    let mut different = proposal.clone();
    different.summary = Some("changed payload".into());
    assert!(matches!(
        host.submit(&mut workspace, different),
        Response::Error {
            code: Code::Conflict,
            ..
        }
    ));
    let status = workspace.proposal_status("mix").unwrap();
    assert!(status.verify_badges.is_some());
    assert!(
        status
            .placement_checks
            .iter()
            .any(|check| matches!(check.overlap, SpatialQueryResult::Unknown { .. }))
    );
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.session(document).unwrap().can_undo());

    let accepted = workspace.decide_proposal(accept("mix")).unwrap().status;
    assert_eq!(accepted.state, State::Accepted);
    assert!(accepted.verify_badges.is_none());
    assert!(matches!(
        host.submit(&mut workspace, proposal),
        Response::ProposalStatus {
            state: State::Accepted,
            ..
        }
    ));
    assert_eq!(
        value(&workspace, document, entity(1), "gain"),
        ComponentValue::U64(5)
    );
    assert_eq!(
        value(&workspace, document, entity(1), "mask"),
        ComponentValue::U64(4)
    );
    assert_eq!(
        value(&workspace, document, entity(1), "tags"),
        tags(&["lit"])
    );
    let after = canonical(&workspace, document);
    assert_ne!(after, before);
    assert!(workspace.undo(document).unwrap());
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.undo(document).unwrap());
    assert!(workspace.redo(document).unwrap());
    assert_eq!(canonical(&workspace, document), after);
    assert!(!workspace.redo(document).unwrap());
}

#[test]
fn subset_requires_created_parents_and_deletion_hierarchy_and_reference_closure() {
    let (mut workspace, document) = workspace();
    let mut host = Host::new();
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let before = canonical(&workspace, document);
    let proposal = wire(
        &snapshot,
        "create",
        &[],
        vec![
            create(entity(5), Some(entity(4))),
            create(entity(4), None),
            create(entity(6), None),
        ],
    );
    assert!(matches!(
        host.submit(&mut workspace, proposal),
        Response::ProposalStatus {
            state: State::Pending,
            ..
        }
    ));
    assert!(
        workspace
            .decide_proposal(subset("create", &[entity(5)]))
            .is_err()
    );
    assert_eq!(canonical(&workspace, document), before);
    workspace
        .decide_proposal(subset("create", &[entity(4), entity(5)]))
        .unwrap();
    assert!(
        workspace
            .session(document)
            .unwrap()
            .preview_scene()
            .entities
            .iter()
            .all(|row| row.id != entity(6))
    );
    let created = canonical(&workspace, document);
    assert!(workspace.undo(document).unwrap());
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.undo(document).unwrap());
    assert!(workspace.redo(document).unwrap());
    assert_eq!(canonical(&workspace, document), created);
    assert!(workspace.undo(document).unwrap());

    let proposal = wire(
        &snapshot,
        "create-under-deletion",
        &[entity(1), entity(2), entity(3)],
        vec![
            create(entity(7), Some(entity(1))),
            Op::DeleteEntity { entity: entity(1) },
            Op::DeleteEntity { entity: entity(2) },
            field_op(entity(3), "link", "None"),
        ],
    );
    assert!(matches!(
        host.submit(&mut workspace, proposal),
        Response::ProposalStatus {
            state: State::Conflict,
            ..
        }
    ));
    assert_eq!(
        workspace
            .decide_proposal(accept("create-under-deletion"))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_eq!(canonical(&workspace, document), before);

    let mut child = create(entity(7), Some(entity(1)));
    if let Op::CreateEntity { components_ron, .. } = &mut child {
        components_ron.insert(
            component().to_string(),
            r#"(gain:9,other:3,mask:0,tags:["base"],link:None)"#.into(),
        );
    }
    let proposal = wire(&snapshot, "create-under-existing", &[], vec![child]);
    assert!(matches!(
        host.submit(&mut workspace, proposal),
        Response::ProposalStatus {
            state: State::Pending,
            ..
        }
    ));
    assert_eq!(
        workspace
            .decide_proposal(accept("create-under-existing"))
            .unwrap()
            .status
            .state,
        State::Accepted
    );
    assert_eq!(
        value(&workspace, document, entity(7), "gain"),
        ComponentValue::U64(9)
    );
    assert_eq!(
        workspace
            .authoring_snapshot(document)
            .unwrap()
            .entity(entity(7))
            .unwrap()
            .parent,
        Some(entity(1))
    );
    assert!(workspace.undo(document).unwrap());
    assert_eq!(canonical(&workspace, document), before);

    let proposal = wire(
        &snapshot,
        "delete",
        &[entity(1), entity(2), entity(3)],
        vec![
            Op::DeleteEntity { entity: entity(1) },
            Op::DeleteEntity { entity: entity(2) },
            field_op(entity(3), "link", "None"),
        ],
    );
    assert!(matches!(
        host.submit(&mut workspace, proposal),
        Response::ProposalStatus {
            state: State::Pending,
            ..
        }
    ));
    assert_eq!(
        workspace
            .decide_proposal(subset("delete", &[entity(1)]))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_eq!(
        workspace
            .decide_proposal(subset("delete", &[entity(1), entity(2)]))
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.session(document).unwrap().can_undo());
    assert_eq!(
        workspace
            .decide_proposal(subset("delete", &[entity(1), entity(2), entity(3)]))
            .unwrap()
            .status
            .state,
        State::Accepted
    );
    let after = canonical(&workspace, document);
    assert_eq!(
        workspace
            .session(document)
            .unwrap()
            .preview_scene()
            .entities
            .len(),
        1
    );
    assert_eq!(
        value(&workspace, document, entity(3), "link"),
        ComponentValue::Null
    );
    assert!(workspace.undo(document).unwrap());
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.undo(document).unwrap());
    assert!(workspace.redo(document).unwrap());
    assert_eq!(canonical(&workspace, document), after);
}

#[test]
fn three_way_merge_uses_a_known_cut_and_disjoint_bits_or_keys() {
    let (mut workspace, document) = workspace();
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let bit_patch = Op::PatchBitmask {
        entity: entity(1),
        component: component().to_string(),
        field_path: "mask".into(),
        set_bits: vec![2],
        clear_bits: Vec::new(),
    };
    let set_patch = Op::PatchSet {
        entity: entity(1),
        component: component().to_string(),
        field_path: "tags".into(),
        add: vec!["proposal".into()],
        remove: Vec::new(),
    };
    let draft = wire(
        &snapshot,
        "merge",
        &[entity(1)],
        vec![
            field_op(entity(1), "gain", "7"),
            bit_patch.clone(),
            set_patch.clone(),
        ],
    );
    workspace
        .apply(
            document,
            EditorCommand::Batch(vec![
                edit(entity(1), "other", ComponentValue::U64(8)),
                edit(entity(1), "mask", ComponentValue::U64(1)),
                edit(entity(1), "tags", tags(&["base", "human"])),
            ]),
        )
        .unwrap();
    assert_eq!(
        workspace.submit_proposal(draft).unwrap().state,
        State::AutoMergeable
    );
    workspace.decide_proposal(accept("merge")).unwrap();
    assert_eq!(
        value(&workspace, document, entity(1), "gain"),
        ComponentValue::U64(7)
    );
    assert_eq!(
        value(&workspace, document, entity(1), "other"),
        ComponentValue::U64(8)
    );
    assert_eq!(
        value(&workspace, document, entity(1), "mask"),
        ComponentValue::U64(5)
    );
    assert_eq!(
        value(&workspace, document, entity(1), "tags"),
        tags(&["base", "human", "proposal"])
    );
    for (id, op) in [
        ("field overlap", field_op(entity(1), "gain", "6")),
        ("bit overlap", bit_patch),
        ("key overlap", set_patch),
    ] {
        let draft = wire(&snapshot, id, &[entity(1)], vec![op]);
        assert_eq!(
            workspace.submit_proposal(draft).unwrap().state,
            State::Conflict,
            "{id}"
        );
        assert_eq!(
            workspace.decide_proposal(accept(id)).unwrap_err().code,
            Code::Conflict
        );
    }
    let mut unknown = wire(
        &snapshot,
        "unseen",
        &[entity(1)],
        vec![field_op(entity(1), "gain", "7")],
    );
    unknown.base_scene_rev = "a".repeat(64);
    assert_eq!(
        workspace.submit_proposal(unknown).unwrap().state,
        State::Stale
    );
}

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
        verified_scene_rev: Some(before.base_scene_rev),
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
    assert_eq!(status.state, State::Pending);
    assert!(status.verify_badges.is_none());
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
            .world_transform_3d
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
        PrefabApplyWorkspace::with_spatial_queries(OverlapProvider),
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
                .local_transform_3d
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
            let root_diff = status
                .diffs
                .iter()
                .find(|diff| diff.entity == entity(1))
                .unwrap();
            assert_eq!(
                root_diff
                    .after
                    .as_ref()
                    .unwrap()
                    .local_transform_3d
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
    root.set(&Transform3d::IDENTITY).unwrap();
    let mut child = SceneEntity::new(entity(7), "Prefab Child");
    child.parent = Some(root.id);
    child.set(&Transform3d::IDENTITY).unwrap();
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

    let mut workspace = PrefabApplyWorkspace::new();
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
