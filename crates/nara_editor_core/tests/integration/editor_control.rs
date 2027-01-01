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

#[test]
fn live_batch_preserves_write_confirmation_before_a_large_primitive_read() {
    use nara_reflect::runtime_wire::{decode_json, encode_json};
    use nara_scene::bridge::{
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES, RUNTIME_BRIDGE_PROTOCOL_VERSION, RuntimeBatchResponse,
        RuntimeOpResult,
    };
    let response = RuntimeBatchResponse {
        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
        session: 1,
        revision: 2,
        error: None,
        results: vec![
            RuntimeOpResult::Written,
            RuntimeOpResult::Value(ComponentValue::List(
                (0..17_000).map(ComponentValue::U64).collect(),
            )),
        ],
    };
    let bytes = encode_json(&response).unwrap();
    assert!(bytes.len() < MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
    assert_eq!(
        decode_json::<RuntimeBatchResponse>(&bytes).unwrap(),
        response
    );
}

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

mod leases;
mod spatial;
