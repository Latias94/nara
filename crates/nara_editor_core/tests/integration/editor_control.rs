use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use nara_core::{AssetId, DocumentId, EntityUuid, Quat, Vec3};
use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorControlRequest as Request,
    EditorControlResponse as Response, EditorIpcErrorCode as Code,
    ProposalDecisionWire as Decision, ProposalOpWire as Op, ProposalStateWire as State,
    SubmitProposalWire, VerifyBadgesWire, transport::EditorControlClient,
};
use nara_editor_core::{EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession};
use nara_editor_core::{
    editor_ipc::{
        AuthoringConflictKind as Kind, AuthoringEditorState, EditorControlServer,
        MAX_AUTHORING_LEASE_PATHS, MAX_AUTHORING_LEASE_TTL_MS,
    },
    spatial_ai::{PlacementQuery, ProposalWorkspace, SpatialQueryProvider, SpatialQueryResult},
};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind, ComponentValueShape, Schema,
};
use nara_scene::{
    authoring::{
        AuthoringSpatialSnapshot, PrefabInstance, SceneAssetRecord, SceneComponent, SceneDocument,
        SceneEntity, prefab::expand_prefabs,
    },
    components::Collider3dSource,
    spatial::{RenderOrder2d, Transform},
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
            Transform::type_schema().unwrap(),
            RenderOrder2d::type_schema().unwrap(),
            Collider3dSource::type_schema().unwrap(),
            nara_scene::components::TilemapSource::type_schema().unwrap(),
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
    root.set(&Transform::IDENTITY).unwrap();
    root.components.insert(component(), properties(None));
    let mut child = SceneEntity::new(entity(2), "Child");
    child.parent = Some(root.id);
    child.set(&Transform::IDENTITY).unwrap();
    let mut observer = SceneEntity::new(entity(3), "Observer");
    observer
        .components
        .insert(component(), properties(Some(child.id)));
    scene.entities = vec![root, child, observer];
    scene
}

fn workspace() -> (ProposalWorkspace, DocumentId) {
    open(ProposalWorkspace::new(), source())
}

fn open(mut workspace: ProposalWorkspace, scene: SceneDocument) -> (ProposalWorkspace, DocumentId) {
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
    Op::SetTransform {
        entity: target,
        translation: position,
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
    }
}

fn transform_edit(target: EntityUuid, position: Vec3) -> EditorCommand {
    EditorCommand::SetComponent {
        entities: vec![target],
        component: ComponentTypeId::new(Transform::COMPONENT_ID),
        value: SceneComponent::known(
            ComponentSchemaVersion::ONE,
            Transform::from_translation(position)
                .encode_component()
                .unwrap(),
        ),
    }
}

#[test]
fn unified_pose_proposal_preserves_painter_order_and_round_trips_undo() {
    let mut scene = source();
    let order = RenderOrder2d {
        layer: 4,
        sub_order: 7.5,
        y_sort_offset: Some(2.0),
        sort_group: Some(9),
    };
    scene.entities[0].set(&order).unwrap();
    let (mut workspace, document) = open(ProposalWorkspace::new(), scene);
    let before = canonical(&workspace, document);
    let cut = workspace.authoring_snapshot(document).unwrap();
    let pose = Transform {
        translation: Vec3::new(2.0, 3.0, 11.0),
        rotation: Quat::from_rotation_y(0.7),
        scale: Vec3::new(-2.0, 3.0, 4.0),
    };
    let proposal = wire(
        &cut,
        "unified-pose",
        &[entity(1)],
        vec![Op::SetTransform {
            entity: entity(1),
            translation: pose.translation,
            rotation: pose.rotation,
            scale: pose.scale,
        }],
    );
    workspace.submit_proposal(proposal).unwrap();
    assert_eq!(canonical(&workspace, document), before);
    workspace.decide_proposal(accept("unified-pose")).unwrap();
    let after = workspace.authoring_snapshot(document).unwrap();
    let row = after.entity(entity(1)).unwrap();
    assert_eq!(row.local_transform, Some(pose));
    assert_eq!(row.world_affine, Some(pose.affine()));
    assert_eq!(row.local_render_order_2d, Some(order));
    assert_eq!(row.world_render_order_2d.unwrap().sub_order, 7.5);
    assert!(workspace.undo(document).unwrap());
    assert_eq!(canonical(&workspace, document), before);
    assert!(!workspace.undo(document).unwrap());
    assert!(workspace.redo(document).unwrap());
    assert_eq!(workspace.authoring_snapshot(document).unwrap(), after);
}

#[test]
fn snapshot_v1_preserves_world_shear_and_separate_painter_order_revisions() {
    use nara_reflect::runtime_wire::{decode_json, encode_json};

    #[derive(serde::Deserialize)]
    struct AffineRow {
        entity: EntityUuid,
        world_affine: Option<[f32; 12]>,
    }
    #[derive(serde::Deserialize)]
    struct AffineSnapshot {
        snapshot_version: u32,
        entities: Vec<AffineRow>,
    }

    let mut scene = source();
    let parent = Transform::from_xyz(3.0, -4.0, 11.0)
        .with_rotation(Quat::from_rotation_y(0.3))
        .with_scale(Vec3::new(-2.0, 3.0, 4.0));
    let child = Transform::from_xyz(1.0, 2.0, 5.0)
        .with_rotation_z(0.7)
        .with_scale(Vec3::new(2.0, 1.0, 0.5));
    scene.entities[0].set(&parent).unwrap();
    scene.entities[1].set(&child).unwrap();
    for (row, sub_order) in scene.entities.iter_mut().zip([1.25, 0.75]) {
        row.set(&RenderOrder2d {
            sub_order,
            ..Default::default()
        })
        .unwrap();
    }
    let (mut workspace, document) = open(ProposalWorkspace::new(), scene);
    let before = workspace.authoring_snapshot(document).unwrap();
    assert_eq!(before.snapshot_version, 1);
    let world = parent.affine() * child.affine();
    assert!(Transform::try_from_affine(world).is_none());
    let row = before.entity(entity(2)).unwrap();
    assert_eq!(row.local_transform, Some(child));
    assert_eq!(row.world_affine, Some(world));
    assert_eq!(row.world_render_order_2d.unwrap().sub_order, 2.0);
    assert!(row.read_dependencies.contains(&entity(1)));
    let encoded = encode_json(&before).unwrap();
    let roundtrip: AuthoringSpatialSnapshot = decode_json(&encoded).unwrap();
    assert_eq!(roundtrip, before);
    let wire_snapshot: AffineSnapshot = decode_json(&encoded).unwrap();
    assert_eq!(wire_snapshot.snapshot_version, 1);
    assert_eq!(
        wire_snapshot
            .entities
            .iter()
            .find(|row| row.entity == entity(2))
            .unwrap()
            .world_affine,
        Some(world.to_cols_array())
    );

    let mut proposal = wire(
        &before,
        "painter-ancestor",
        &[entity(2)],
        vec![transform(entity(2), Vec3::Y)],
    );
    proposal.spatial_read_revs = before.spatial_read_revs([entity(2)]);
    workspace.submit_proposal(proposal).unwrap();
    workspace
        .apply(
            document,
            EditorCommand::SetField {
                entities: vec![entity(1)],
                component: ComponentTypeId::new(RenderOrder2d::COMPONENT_ID),
                path: "sub_order".parse().unwrap(),
                value: ComponentValue::f64(2.25).unwrap(),
            },
        )
        .unwrap();
    let after = workspace.authoring_snapshot(document).unwrap();
    let changed = after.entity(entity(2)).unwrap();
    assert_eq!(changed.world_affine, Some(world));
    assert_eq!(changed.world_render_order_2d.unwrap().sub_order, 3.0);
    assert_ne!(changed.entity_rev, row.entity_rev);
    let status = workspace.proposal_status("painter-ancestor").unwrap();
    assert_eq!(status.state, State::Stale);
    assert!(status.conflict_entities.contains(&entity(1)));
    assert!(
        workspace
            .decide_proposal(accept("painter-ancestor"))
            .is_err()
    );
    assert!(workspace.undo(document).unwrap());
    assert_eq!(workspace.authoring_snapshot(document).unwrap(), before);
    assert_eq!(
        workspace.proposal_status("painter-ancestor").unwrap().state,
        State::Stale
    );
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

fn canonical(workspace: &ProposalWorkspace, document: DocumentId) -> String {
    let session = workspace.session(document).unwrap();
    session
        .document()
        .scene()
        .to_ron_with(session.registry().catalog().components())
        .unwrap()
}

fn value(
    workspace: &ProposalWorkspace,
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
    state: AuthoringEditorState,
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
            state: AuthoringEditorState::default(),
            server,
            runtime,
            workspace_root,
        }
    }

    fn request(&mut self, workspace: &mut ProposalWorkspace, request: Request) -> Response {
        self.request_with_state(workspace, request, true)
    }

    fn request_with_state(
        &mut self,
        workspace: &mut ProposalWorkspace,
        request: Request,
        snapshot: bool,
    ) -> Response {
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
            if snapshot {
                self.server
                    .poll_with_authoring_state(workspace, None, &self.state);
            } else {
                self.server.poll(workspace, None);
            }
            if let Ok(reply) = recv.try_recv() {
                break reply.unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "editor control request timed out"
            );
            thread::yield_now();
        };
        assert_eq!(reply.request_id, 42);
        reply.response
    }

    fn submit(
        &mut self,
        workspace: &mut ProposalWorkspace,
        proposal: SubmitProposalWire,
    ) -> Response {
        self.request(workspace, Request::SubmitProposal { proposal })
    }
}

#[test]
fn editor_endpoint_mixed_versions_preserve_the_newest_boot_epoch() {
    use nara_dev_protocol::editor_ipc::{EditorIpcEndpointRecord, transport::DiscoveredEndpoint};
    use nara_reflect::runtime_wire::{decode_json, encode_json};

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Discovery {
        endpoint: EditorIpcEndpointRecord,
        client_half_token_hex: String,
        server_half_token_hex: String,
    }

    let host = Host::new();
    let discovery_path = host.server.discovery_path().to_owned();
    let mut record: Discovery = decode_json(&std::fs::read(&discovery_path).unwrap()).unwrap();
    assert_eq!(record.endpoint.protocol_version, 1);
    record.endpoint.protocol_version = 2;
    let published = encode_json(&record).unwrap();
    std::fs::write(&discovery_path, &published).unwrap();
    assert_eq!(
        DiscoveredEndpoint::discover(host.runtime.path(), &host.workspace_root)
            .map(drop)
            .unwrap_err()
            .code,
        Code::ProtocolMismatch
    );
    assert_eq!(
        EditorControlServer::bind(host.runtime.path(), &host.workspace_root, 12)
            .map(drop)
            .unwrap_err()
            .code,
        Code::Conflict
    );
    assert_eq!(std::fs::read(&discovery_path).unwrap(), published);
    let newer = EditorControlServer::bind(host.runtime.path(), &host.workspace_root, 14).unwrap();
    assert_eq!(newer.endpoint().protocol_version, 1);
    assert_eq!(newer.endpoint().boot_epoch, 14);
    drop(host.server);
    assert_eq!(
        DiscoveredEndpoint::discover(host.runtime.path(), &host.workspace_root)
            .unwrap()
            .record(),
        newer.endpoint()
    );
}

#[test]
fn ending_a_promoted_gesture_without_a_document_change_leaves_it_pending() {
    let target = entity(1);
    let mut scene = source();
    scene.entities[0]
        .set(&nara_scene::components::TilemapSource {
            projection: Default::default(),
            tileset: nara_asset::AssetProductRef::primary(
                AssetId::try_from_uuid(entity(99).as_uuid()).unwrap(),
            ),
            tile_size: nara_core::Vec2::ONE,
            width: 1,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: nara_reflect::PackedU16(vec![0]),
        })
        .unwrap();
    let (workspace, document) = open(ProposalWorkspace::new(), scene.clone());
    let mut second_scene = source();
    second_scene.id = "e758d936-79b6-4bb5-97a1-a1497b6725cb".parse().unwrap();
    let (mut workspace, other_document) = open(workspace, second_scene);
    let snapshot = workspace.authoring_snapshot(document).unwrap();
    let proposal = wire(
        &snapshot,
        "review",
        &[target],
        vec![transform(target, Vec3::X)],
    );
    workspace.submit_proposal(proposal).unwrap();
    let decision = || Decision::PromoteToGizmo {
        proposal_id: "review".into(),
        entity: target,
    };
    let lease = workspace
        .decide_proposal(decision())
        .unwrap()
        .gizmo_lease
        .unwrap();
    assert!(
        !workspace
            .end_gesture(other_document, lease.gesture())
            .unwrap()
    );
    assert_eq!(
        workspace.proposal_status("review").unwrap().state,
        State::DeferredByLease
    );

    assert!(
        workspace
            .apply_gesture(
                document,
                lease.gesture(),
                transform_edit(target, Vec3::ZERO)
            )
            .unwrap()
    );
    assert!(!workspace.end_gesture(document, lease.gesture()).unwrap());
    assert_eq!(
        workspace.proposal_status("review").unwrap().state,
        State::Pending
    );
    assert!(!workspace.session(document).unwrap().can_undo());

    let lease = workspace
        .decide_proposal(decision())
        .unwrap()
        .gizmo_lease
        .unwrap();
    workspace
        .apply_gesture(
            document,
            lease.gesture(),
            transform_edit(target, Vec3::ZERO),
        )
        .unwrap();
    assert!(
        nara_editor_core::DocumentWorkspaceEdit::from(&mut workspace)
            .paint_local_cells(document, &lease, target, 0, &[0])
            .unwrap()
    );
    workspace.end_gesture(document, lease.gesture()).unwrap();
    assert_eq!(
        workspace.session(document).unwrap().document().scene(),
        &scene
    );
    assert_eq!(
        workspace.proposal_status("review").unwrap().state,
        State::Pending
    );

    let lease = workspace
        .decide_proposal(decision())
        .unwrap()
        .gizmo_lease
        .unwrap();
    assert!(workspace.end_gesture(document, lease.gesture()).unwrap());
    assert_eq!(
        workspace.proposal_status("review").unwrap().state,
        State::Accepted
    );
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
