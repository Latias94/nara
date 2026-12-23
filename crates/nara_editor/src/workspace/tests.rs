use super::*;
use nara_core::Vec3;
use nara_editor_play::play::{
    LiveFieldAddress, LiveFieldSample, LiveSampleStamp, LiveSceneInstanceId, PlayBaselineSnapshot,
    PostPlayReview, SamplePhase,
};
use nara_editor_viewport::viewport::{Gizmo2D, GizmoDelta2D, GizmoSelection2D, WorldPoint};

#[test]
fn bad_tool_caches_warn_without_preventing_project_open() {
    let project = copy_vault_project();
    let root = project.path();
    fs::create_dir(root.join(".nara")).unwrap();
    let wrong_identity = r#"{"protocol_major":1,"project_identity":"Other",
        "manifest":{"target":"desktop","purpose":"runtime","host":"desktop",
        "source":"game","schema_providers":[],"products":[],"tools":[]}}"#;
    for (text, expected) in [
        ("{", "tool_describe.json"),
        (wrong_identity, "identity mismatch"),
    ] {
        fs::write(root.join(".nara/tool_describe.json"), text).unwrap();
        let ws = Workspace::open(root, ProjectTrust::Untrusted, None).unwrap();
        assert_eq!(
            ws.tool_status.active_health,
            Some(nara_editor_core::ToolHealth::Degraded)
        );
        assert!(ws.console.entries().iter().any(|line| {
            line.severity == DiagnosticSeverity::Warning && line.message.contains(expected)
        }));
        assert!(!root.join(".nara/tools.lock").exists());
    }
}

#[test]
fn hierarchy_authoring_commands_are_single_step_undoable() {
    let (_copy, mut ws) = fixture();
    let parent = ws.create(Vec2::ZERO, None, None).unwrap();
    let before_child = ws.session().preview_scene().clone();
    let child = ws.create_child(Vec2::ONE, Vec3::ZERO, false).unwrap();
    assert!(ws.undo());
    assert_eq!(ws.session().preview_scene(), &before_child);
    assert!(ws.redo());
    assert_eq!(
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == child)
            .unwrap()
            .parent,
        Some(parent)
    );
    let before_duplicate = ws.session().preview_scene().clone();
    ws.select([child]);
    assert!(ws.duplicate_selection());
    let duplicate = ws.session().selection().active().unwrap();
    assert_ne!(duplicate, child);
    let original = before_duplicate
        .entities
        .iter()
        .find(|row| row.id == child)
        .unwrap();
    let copy = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == duplicate)
        .unwrap();
    assert_eq!(copy.components, original.components);
    assert_eq!(copy.parent, original.parent);
    assert_ne!(copy.name, original.name);
    assert!(ws.undo());
    assert_eq!(ws.session().preview_scene(), &before_duplicate);
    assert!(
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .all(|row| row.id != duplicate)
    );
    ws.select([child]);
    assert!(ws.unparent_selection());
    assert!(
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == child)
            .unwrap()
            .parent
            .is_none()
    );
    assert!(ws.undo());
    assert_eq!(
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == child)
            .unwrap()
            .parent,
        Some(parent)
    );
    assert!(ws.apply(EditorCommand::Reparent {
        entities: vec![child],
        parent: None
    }));
    assert!(ws.undo());
    let scene_before_cycle = ws.session().preview_scene().clone();
    assert!(!ws.apply(EditorCommand::Reparent {
        entities: vec![parent],
        parent: Some(child)
    }));
    assert_eq!(ws.session().preview_scene(), &scene_before_cycle);
    ws.select([]);
    let root = ws.create_child(Vec2::ZERO, Vec3::ZERO, true).unwrap();
    let row = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == root)
        .unwrap();
    assert!(row.parent.is_none());
    assert!(
        row.typed::<nara_scene::spatial::Transform>()
            .unwrap()
            .is_some()
    );
}

#[test]
fn parent_to_previous_sibling_uses_one_history_entry() {
    let (_copy, mut ws) = fixture();
    let first = ws.create(Vec2::ZERO, None, None).unwrap();
    let second = ws.create(Vec2::ONE, None, None).unwrap();
    let selected = first.max(second);
    let mut roots: Vec<_> = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .filter(|row| row.parent.is_none())
        .map(|row| row.id)
        .collect();
    roots.sort_unstable();
    let previous = roots[roots.iter().position(|id| *id == selected).unwrap() - 1];
    ws.select([selected]);
    let before = ws.session().preview_scene().clone();
    let depth = ws.documents.undo_status(ws.active_tab().id).depth;
    assert!(ws.parent_to_previous_sibling());
    assert_eq!(
        ws.documents.undo_status(ws.active_tab().id).depth,
        depth + 1
    );
    assert_eq!(
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == selected)
            .unwrap()
            .parent,
        Some(previous)
    );
    assert!(ws.undo());
    assert_eq!(ws.session().preview_scene(), &before);
}

#[test]
fn safe_asset_creation_rejects_escaping_names_and_writes_prefabs() {
    let (_copy, mut ws) = fixture();
    assert!(ws.create_asset_document("", "phase-two", true).is_ok());
    assert!(
        ws.project
            .asset_directory()
            .join("phase-two.prefab.ron")
            .exists()
    );
    assert!(ws.create_asset_folder("nested").is_ok());
    assert!(ws.create_asset_document("../escape", "bad", false).is_err());
    assert!(
        ws.create_asset_document("nested", "bad/name", false)
            .is_err()
    );
    for invalid in [
        "",
        "../escape",
        "/absolute",
        "nested/../../escape",
        "hidden/.folder",
        "CON",
        "trailing.",
        "bad\\name",
    ] {
        assert!(ws.create_asset_folder(invalid).is_err(), "{invalid}");
        assert!(
            ws.create_asset_document("", invalid, false).is_err(),
            "{invalid}"
        );
    }
    assert!(
        ws.create_asset_document("nested/deeper", "SafeScene", false)
            .is_ok()
    );
    let scene_path = VfsPath::new("nested/deeper/SafeScene.scene.ron").unwrap();
    assert!(
        ws.assets
            .entries()
            .iter()
            .any(|entry| entry.path == scene_path)
    );
    assert!(ws.project.asset_reference(&scene_path).is_some());
    assert!(ws.open_asset(&scene_path));
    assert!(ws.session().preview_scene().entities.is_empty());
    let path = ws.project.asset_directory().join(scene_path.as_str());
    let original = fs::read(&path).unwrap();
    assert!(
        ws.create_asset_document("nested/deeper", "SafeScene", false)
            .is_err()
    );
    assert!(
        ws.create_asset_document("nested/deeper", "safescene", false)
            .is_err()
    );
    assert_eq!(fs::read(path).unwrap(), original);
    assert!(ws.open_asset(&VfsPath::new("phase-two.prefab.ron").unwrap()));
    assert!(ws.session().preview_scene().entities.is_empty());
}

#[test]
fn switch_and_gizmo_samples_invalidate_preview() {
    let (_copy, mut ws) = fixture();
    let first = ws.preview_revision();
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    assert_ne!(ws.preview_revision().document.id, first.document.id);
    assert!(ws.switch_tab(first.document.id));
    assert_eq!(ws.preview_revision(), first);
    let id = ws.create(Vec2::ZERO, None, None).unwrap();
    let before = ws.preview_revision();
    let gizmo = Gizmo2D::new(WorldPoint(Vec2::ZERO), 0.0).unwrap();
    let mut drag =
        GizmoSelection2D::begin_in_workspace(&mut ws.documents, first.document.id, gizmo, |_| None)
            .unwrap()
            .unwrap();
    for offset in [1.0, 2.0] {
        let stamp = ws.preview_revision();
        assert!(
            drag.apply_in_workspace(
                &mut ws.documents,
                first.document.id,
                GizmoDelta2D::Translation(Vec2::splat(offset))
            )
            .unwrap()
        );
        assert_ne!(stamp.document, ws.preview_revision().document);
    }
    assert!(
        drag.finish_in_workspace(&mut ws.documents, first.document.id, true)
            .unwrap()
    );
    assert_ne!(ws.preview_revision(), before);
    assert!(ws.undo());
    let row = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(
        row.typed::<Transform>().unwrap().unwrap().translation,
        Vec3::ZERO
    );
}

#[test]
fn stale_reload_restores_all_request_flags() {
    let (_copy, mut ws) = fixture();
    let prepared = PreparedReload {
        guard: ws.reload_guard(),
        project: ws.project.clone(),
        disks: BTreeMap::new(),
        prefabs: BTreeMap::new(),
        assets: PreviewAssets::default(),
    };
    ws.create(Vec2::ZERO, None, None).unwrap();
    ws.pending_reload_flags = hot_reload::PREVIEW;
    let flags = hot_reload::EXTERNAL | hot_reload::DISCOVER;
    assert!(!ws.apply_prepared_reload(flags, Ok(prepared), false));
    assert_eq!(ws.pending_reload_flags, flags | hot_reload::PREVIEW);
}

#[test]
fn post_play_capture_targets_launch_document_after_tab_switch() {
    let (_copy, mut ws) = fixture();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    let owner = ws.active_tab().id;
    stage_post_play_review(&mut ws, entity);
    assert_eq!(ws.live_deltas.len(), 1);
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    assert!(ws.keep_live_all());
    assert!(!ws.session().is_dirty());
    assert!(ws.switch_tab(owner));
    let rotation = |ws: &Workspace| {
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == entity)
            .unwrap()
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .z_angle()
    };
    assert!((rotation(&ws) - 1.25).abs() < 1e-6);
    assert!(ws.undo());
    assert_eq!(rotation(&ws), 0.0);
}

pub(crate) fn stage_post_play_review(ws: &mut Workspace, entity: EntityUuid) {
    let baseline = PlayBaselineSnapshot::for_instance_with_schemas(
        ws.session().preview_scene().clone(),
        ws.session().registry().catalog().clone(),
        9,
        LiveSceneInstanceId(1),
    );
    let sample = LiveFieldSample {
        field_version: None,
        translation: None,
        stamp: LiveSampleStamp {
            session_epoch: 9,
            control_gen: 1,
            fixed_tick: 3,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target: baseline.provenance(entity).unwrap().target,
            component: ComponentTypeId::new("nara.Transform"),
            path: "rotation".parse().unwrap(),
        },
        value: rotation_value(1.25),
    };
    ws.review_live(PostPlayReview::new(baseline, None, false, [sample]).unwrap());
    ws.post_play_review_open = true;
}

#[test]
fn native_workspace_services_ipc_on_request_wakes_only() {
    use nara_project::workflow::mcp::{McpOptions, serve_io};
    let (_copy, mut ws) = fixture();
    let runtime = tempfile::tempdir().unwrap();
    let (notify, events) = std::sync::mpsc::channel();
    let finish = notify.clone();
    ws.wake = Some(std::sync::Arc::new(move || {
        let _ = notify.send(true);
    }));
    ws.bind_control_at(runtime.path());
    assert!(matches!(
        events.recv_timeout(std::time::Duration::from_millis(250)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    let server = ws.ipc.as_ref().unwrap();
    let path = server.discovery_path().to_owned();
    let nonce = server.endpoint().owner_nonce.clone();
    let project = ws.project.directory().to_owned();
    let directory = runtime.path().to_owned();
    let client = std::thread::spawn(move || {
        let request=br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"editor-test","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nara_editor_live_snapshot","arguments":{"mode":"status"}}}
"#;
        let mut output = Vec::new();
        serve_io(
            &project,
            &McpOptions {
                trusted: true,
                editor_ipc: true,
            },
            Some(&directory),
            std::io::Cursor::new(request),
            &mut output,
        )
        .unwrap();
        finish.send(false).unwrap();
        String::from_utf8(output).unwrap()
    });
    let mut dispatched = false;
    while events
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
    {
        dispatched |= ws.poll_control();
    }
    assert!(dispatched);
    let reply = client.join().unwrap();
    assert!(
        reply.contains(&nonce) && reply.contains(r#""active":false"#),
        "{reply}"
    );
    ws.shutdown();
    assert!(!path.exists());
}

#[test]
fn save_summary_distinguishes_committed_drafts_and_disk_conflicts() {
    let (_copy, mut ws) = fixture();
    let tab = ws.active_tab().id;
    let draft_only = ws.save(1);
    assert!(draft_only.saved_documents.is_empty());
    assert_eq!(draft_only.pending_drafts, 1);
    assert_eq!(draft_only.dirty_untitled, 0);
    let entity = ws.create(Vec2::ONE, None, None).unwrap();
    let saved = ws.save(1);
    assert_eq!(saved.saved_documents, [tab]);
    assert!(saved.failures.is_empty());
    // The fixture deliberately omits the game schema cache. Preserve these
    // records on disk while reporting their distinct schema diagnostics.
    assert!(
        saved
            .cook_diagnostics
            .iter()
            .any(|(_, d)| d.component.as_str() == "night-relay.Pilot")
    );
    assert!(
        saved
            .cook_diagnostics
            .iter()
            .all(|(_, d)| d.message.contains("schema"))
    );
    assert!(saved.warnings.is_empty(), "{saved:?}");
    assert_eq!(saved.pending_drafts, 1);
    let path = ws.session().document().path().unwrap().to_owned();
    assert!(ws.apply(EditorCommand::Rename {
        entity,
        name: "Changed".into()
    }));
    std::fs::write(&path, "external change").unwrap();
    let failed = ws.save(1);
    assert_eq!(failed.pending_drafts, 1);
    assert!(failed.saved_documents.is_empty());
    assert!(!failed.failures.is_empty());
    assert!(ws.has_dirty_documents());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "external change");
}

#[test]
fn save_summary_reports_the_saved_entity_and_missing_mesh() {
    let project = copy_vault_project();
    let mut ws = Workspace::open(project.path(), ProjectTrust::Untrusted, None).unwrap();
    let entity = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.name == "Maintenance station")
        .unwrap()
        .id;
    assert!(ws.apply(EditorCommand::SetField {
        entities: vec![entity],
        component: ComponentTypeId::new("nara.Collider3dSource"),
        path: ComponentFieldPath::from_fields(["shape"]),
        value: ComponentValue::String("mesh_bounds".into()),
    }));
    let summary = ws.save(1);
    assert_eq!(summary.saved_documents, [ws.active_tab().id]);
    assert_eq!(summary.pending_drafts, 1);
    assert!(summary.failures.is_empty());
    assert_eq!(summary.cook_diagnostics.len(), 1);
    let (document, diagnostic) = &summary.cook_diagnostics[0];
    assert_eq!(*document, ws.active_tab().id);
    assert_eq!(diagnostic.entity, entity);
    assert!(diagnostic.message.contains("mesh asset for mesh_bounds"));
}

#[test]
fn saved_prefab_revalidates_clean_dependents_without_counting_writes() {
    let (_root, mut ws) = fixture();
    let scene = ws.active_tab().id;
    assert!(ws.open_asset(&VfsPath::new("power-cell.prefab.ron").unwrap()));
    let prefab = ws.active_tab().id;
    let root = ws.session().preview_scene().entities[0].id;
    assert!(ws.apply(EditorCommand::SetField {
        entities: vec![root],
        component: ComponentTypeId::new("nara.ColliderSource"),
        path: ComponentFieldPath::from_fields(["radius"]),
        value: ComponentValue::f64(0.).unwrap()
    }));
    let summary = ws.save(0);
    assert_eq!(summary.saved_documents, [prefab]);
    assert!(summary.failures.is_empty());
    for id in [scene, prefab] {
        assert!(
            summary
                .cook_diagnostics
                .iter()
                .any(|(doc, d)| *doc == id && d.message.contains("radius")),
            "{summary:?}"
        );
    }
}

#[test]
fn drafts_warn_when_an_unopened_prefab_has_changed_on_disk() {
    let (_root, mut ws) = fixture();
    let path = ws.project.asset_directory().join("power-cell.prefab.ron");
    let before = ws.session().preview_scene().clone();
    let external = std::fs::read_to_string(&path)
        .unwrap()
        .replace("radius: 15.0", "radius: 20.0");
    std::fs::write(&path, &external).unwrap();
    let summary = ws.save(1);
    assert_eq!(summary.pending_drafts, 1);
    assert!(summary.saved_documents.is_empty());
    assert!(
        summary
            .warnings
            .iter()
            .any(|w| w.contains("Unopened prefab") && w.contains("may be stale"))
    );
    assert!(
        ws.console
            .entries()
            .back()
            .unwrap()
            .message
            .contains("may be stale")
    );
    assert_eq!(ws.session().preview_scene(), &before);
    assert_eq!(std::fs::read_to_string(path).unwrap(), external);
}

#[test]
fn product_link_errors_reach_inspector_and_save() {
    use nara_asset::{AssetProductRef, ImportedProductId};
    use nara_scene::components::{Collider3dSource, ModelScene3dSource};
    let root = copy_vault_project();
    let mut ws = Workspace::open(root.path(), ProjectTrust::Untrusted, None).unwrap();
    let source = ws
        .project
        .asset_reference(&VfsPath::new("relay-robot.glb").unwrap())
        .unwrap();
    let primary = AssetProductRef::primary(source.id);
    let missing = AssetProductRef::new(
        source.id,
        ImportedProductId::parse_subproduct("27ce4674-75a9-5770-9a32-cffda4f71946").unwrap(),
    );
    let mut commands = vec![EditorCommand::DeclareAsset(source)];
    for (shape, product, expected) in [
        ("mesh_bounds", missing, "missing mesh"),
        ("mesh_trimesh", primary, "wrong product kind"),
        ("convex_hull_set", missing, "NCVX"),
        ("model", primary, "NCVX"),
    ] {
        let mut row = SceneEntity::new(
            EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap(),
            shape,
        );
        if shape == "model" {
            row.set(&ModelScene3dSource {
                model: product,
                material: None,
                enable_cameras: false,
                enable_shadows: false,
                animation_root: None,
                collider: "convex_hull_set".into(),
            })
            .unwrap();
        } else {
            row.set(&Collider3dSource {
                shape: shape.into(),
                mesh: Some(product),
                ..Default::default()
            })
            .unwrap();
        }
        let diagnostics = ws.project.product_diagnostics(&row);
        assert_eq!(diagnostics.len(), 1, "{shape}");
        assert!(diagnostics[0].message.contains(expected), "{diagnostics:?}");
        commands.push(EditorCommand::Create(row));
    }
    assert!(ws.apply(EditorCommand::Batch(commands)));
    let summary = ws.save(0);
    assert_eq!(summary.cook_diagnostics.len(), 4, "{summary:?}");
    for (_, diagnostic) in &summary.cook_diagnostics {
        let model = nara_editor_core::InspectorModel::for_project_targets(
            ws.session(),
            &[diagnostic.entity],
            &ws.project,
        );
        assert_eq!(model.cook_diagnostics, std::slice::from_ref(diagnostic));
    }
    assert_eq!(summary.saved_documents, [ws.active_tab().id]);
}

#[test]
fn dangling_references_and_opaque_records_remain_lossless_with_distinct_diagnostics() {
    use nara_reflect::{
        ComponentCapability, ComponentFieldId, ComponentFieldSchema, ComponentSchema,
        ComponentSchemaVersion, ComponentValueShape,
    };
    let root = copy_vault_project();
    let mut ws = Workspace::open(root.path(), ProjectTrust::Untrusted, None).unwrap();
    let component = ComponentTypeId::new("test.Link");
    let schema = ComponentSchema::new(component.clone(), "Link", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("link"),
            "Link",
            ComponentFieldPath::from_fields(["link"]),
            ComponentValueShape::EntityRef,
        )
        .with_capabilities(
            ComponentCapability::SCENE_AUTHORING
                .iter()
                .copied()
                .chain([ComponentCapability::EntityRef]),
        )]);
    let registry = EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    ws.documents.set_registry_all(registry).unwrap();
    let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let missing = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
    let mut row = SceneEntity::new(id, "Dangling");
    row.components.insert(
        component,
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("link", ComponentValue::EntityReference(missing))]),
        ),
    );
    let opaque = ComponentTypeId::new("test.Opaque");
    row.components.insert(
        opaque.clone(),
        SceneComponent::Unknown(nara_scene::authoring::UnknownComponent {
            type_id: opaque,
            version: ComponentSchemaVersion::ONE,
            raw: nara_scene::authoring::RawRon::from_ron("(payload: 77)").unwrap(),
        }),
    );
    assert!(ws.apply(EditorCommand::Create(row)));
    let inline =
        nara_editor_core::InspectorModel::for_session_targets(ws.session(), &[id]).cook_diagnostics;
    assert_eq!(inline.len(), 2);
    assert!(
        inline
            .iter()
            .any(|d| d.message.contains("dangling") && d.message.contains(&missing.to_string()))
    );
    assert!(inline.iter().any(|d| d.message.contains("schema")));
    let saved = ws.save(0);
    assert_eq!(saved.saved_documents, [ws.active_tab().id], "{saved:?}");
    assert_eq!(
        saved
            .cook_diagnostics
            .into_iter()
            .map(|(_, d)| d)
            .collect::<Vec<_>>(),
        inline
    );
    let text = std::fs::read_to_string(ws.session().document().path().unwrap()).unwrap();
    assert!(text.contains("payload") && text.contains("77") && text.contains(&missing.to_string()));
}

#[test]
fn reparent_preserves_unified_world_pose_and_painter_order_in_one_step() {
    use nara_core::Quat;
    use nara_scene::spatial::RenderOrder2d;
    let (_copy, mut ws) = fixture();
    let parent = EntityUuid::try_random().unwrap();
    let mut row = SceneEntity::new(parent, "Rig");
    let parent_pose = Transform {
        rotation: Quat::from_rotation_y(0.75),
        scale: Vec3::splat(3.),
        ..Transform::from_xyz(-4., 2., 5.)
    };
    row.set(&parent_pose).unwrap();
    row.set(&RenderOrder2d {
        sub_order: 1.25,
        ..Default::default()
    })
    .unwrap();
    assert!(ws.apply(EditorCommand::Create(row)));
    let child = EntityUuid::try_random().unwrap();
    let mut row = SceneEntity::new(child, "Probe");
    let pose = Transform {
        rotation: Quat::from_rotation_z(-0.1),
        ..Transform::from_xyz(10., 5., 7.)
    };
    row.set(&pose).unwrap();
    row.set(&RenderOrder2d {
        sub_order: 0.75,
        ..Default::default()
    })
    .unwrap();
    assert!(ws.apply(EditorCommand::Create(row)));
    let before = ws.session().document().scene().clone();
    for destination in [Some(parent), None] {
        let prior = ws.session().document().scene().clone();
        assert!(ws.reparent_entity(child, destination));
        let row = ws
            .session()
            .document()
            .scene()
            .entities
            .iter()
            .find(|row| row.id == child)
            .unwrap();
        assert_eq!(row.parent, destination);
        let local = row.typed::<Transform>().unwrap().unwrap();
        let parent_transform = destination.map_or(Transform::IDENTITY, |_| parent_pose);
        assert!((parent_transform.affine() * local.affine()).abs_diff_eq(pose.affine(), 1e-4));
        let parent_order = destination.map_or(0.0, |_| 1.25);
        assert_eq!(
            parent_order + row.typed::<RenderOrder2d>().unwrap().unwrap().sub_order,
            0.75
        );
        assert!(ws.undo());
        assert_eq!(ws.session().document().scene(), &prior);
        assert!(ws.redo());
    }
    assert!(ws.undo() && ws.undo());
    assert_eq!(ws.session().document().scene(), &before);
}

#[test]
fn groups_compensate_only_the_first_unified_transform() {
    let (_tmp, mut ws) = fixture();
    let [parent, group, planar, spatial] =
        std::array::from_fn(|_| EntityUuid::try_random().unwrap());
    let mut root = SceneEntity::new(parent, "Parent");
    root.set(&Transform::from_xyz(7., 1., 4.)).unwrap();
    let mut a = SceneEntity::new(planar, "2D");
    a.parent = Some(group);
    a.set(&Transform::IDENTITY).unwrap();
    let mut b = SceneEntity::new(spatial, "3D");
    b.parent = Some(planar);
    b.set(&Transform::IDENTITY).unwrap();
    for row in [root, SceneEntity::new(group, "Group"), a, b] {
        assert!(ws.apply(EditorCommand::Create(row)));
    }
    let before = ws.session().document().scene().clone();
    assert!(ws.reparent_entity(group, Some(parent)));
    let rows = &ws.session().document().scene().entities;
    let row = |id| rows.iter().find(|r| r.id == id).unwrap();
    assert!(row(group).components.is_empty());
    assert_eq!(
        row(planar).typed::<Transform>().unwrap().unwrap(),
        Transform::from_xyz(-7., -1., -4.)
    );
    assert_eq!(
        row(spatial).typed::<Transform>().unwrap().unwrap(),
        Transform::IDENTITY
    );
    assert_eq!(row(spatial).parent, Some(planar));
    assert!(ws.undo());
    assert_eq!(&before, ws.session().document().scene());
}

#[test]
fn restore_skips_a_newer_sidecar_conflict() {
    let (_tmp, mut ws) = fixture();
    let root = ws.project.directory().to_owned();
    let assets = ws.project.asset_directory().to_owned();
    for path in ["earlier.png", "later.png"] {
        std::fs::write(assets.join(path), [9]).unwrap();
        nara_editor_core::delete_project_asset(&root, path, false).unwrap();
    }
    std::fs::write(assets.join("later.png.meta"), [3]).unwrap();
    ws.restore_latest_asset().unwrap();
    assert_eq!(std::fs::read(assets.join("earlier.png")).unwrap(), [9]);
    assert_eq!(std::fs::read(assets.join("later.png.meta")).unwrap(), [3]);
    assert!(!assets.join("later.png").exists());
}

#[test]
fn reparent_preserves_state_on_singular_parent_rejection() {
    use nara_scene::spatial::Transform;
    let (_copy, mut ws) = fixture();
    for spatial in [false, true] {
        let parent = EntityUuid::try_random().unwrap();
        let mut row = SceneEntity::new(parent, "Zero scale");
        let child = if spatial {
            row.set(&Transform {
                scale: Vec3::ZERO,
                ..Transform::IDENTITY
            })
            .unwrap();
            ws.create_3d(Vec3::ONE).unwrap()
        } else {
            row.set(&Transform {
                scale: Vec3::new(1.0, 0.0, 1.0),
                ..Transform::IDENTITY
            })
            .unwrap();
            ws.create(Vec2::ONE, None, None).unwrap()
        };
        assert!(ws.apply(EditorCommand::Create(row)));
        let before = ws.session().stamp();
        let result = ws.documents.apply(
            before.id,
            EditorCommand::Reparent {
                entities: vec![child],
                parent: Some(parent),
            },
        );
        assert!(
            matches!(result, Err(nara_editor_core::EditorError::SingularParent(id)) if id == parent),
            "{result:?}"
        );
        assert_eq!(ws.session().stamp(), before);
    }
}

#[test]
fn external_import_returns_before_copy_and_publishes_index_only_on_poll() {
    let (project, mut ws) = fixture();
    let source = project.path().join("incoming.2d.wesl");
    fs::write(&source, "// import").unwrap();
    let path = VfsPath::new("incoming.2d.wesl").unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    ws.scheduler.submitter().submit(
        JobLane::IoBounded,
        Some("import".into()),
        "block import",
        move |_| {
            wait.recv().unwrap();
            Background::Process
        },
    );
    ws.queue_external_files("", std::slice::from_ref(&source));
    let before = project.path().join("assets/incoming.2d.wesl").exists();
    release.send(()).unwrap();
    assert!(!before);
    ws.scheduler.wait_for_lane(JobLane::IoBounded);
    assert!(ws.project.asset_reference(&path).is_none());
    assert!(ws.poll_jobs());
    assert!(ws.project.asset_reference(&path).is_some());
    assert_eq!(ws.selected_asset.as_ref(), Some(&path));
    assert_eq!(
        fs::read_to_string(project.path().join("assets/incoming.2d.wesl")).unwrap(),
        "// import"
    );
}

#[test]
fn rapid_autosaves_recover_the_latest_revision_and_cleaning_invalidates_old_snapshots() {
    use std::time::{Duration, Instant};
    let (project, mut ws) = fixture();
    let key = format!("autosave/{}", ws.active_tab().id);
    let (release, wait) = std::sync::mpsc::channel();
    let (started, ready) = std::sync::mpsc::channel();
    ws.scheduler
        .submitter()
        .submit_coalesced(JobLane::IoBounded, key, "in flight", move |_| {
            started.send(()).unwrap();
            wait.recv().unwrap();
            Background::Process
        });
    ready.recv().unwrap();
    let now = Instant::now();
    ws.create(Vec2::ZERO, None, None).unwrap();
    ws.tick_autosave(now);
    for i in 1..=10 {
        ws.create(Vec2::splat(i as f32), None, None).unwrap();
        ws.tick_autosave(now + Duration::from_secs(i * 30));
    }
    let status = ws.scheduler.progress_snapshot();
    release.send(()).unwrap();
    assert_eq!((status.active_count, status.queued_count), (1, 1));
    ws.drain_background_jobs_for_test();
    let expected = ws.session().document().scene().clone();
    drop(ws);
    let mut reopened = Workspace::open(project.path(), ProjectTrust::Untrusted, None).unwrap();
    reopened.recover_autosave();
    assert_eq!(reopened.session().document().scene(), &expected);
    let old = reopened.session().autosave_snapshot().unwrap().unwrap();
    reopened.clear_autosaves(true);
    assert!(
        !old.write(&std::sync::atomic::AtomicBool::new(false))
            .unwrap()
    );
    assert!(reopened.session().write_autosave().unwrap());
    assert!(reopened.undo());
    reopened.tick_autosave(now);
    reopened.drain_background_jobs_for_test();
    let root = reopened.project.directory();
    let path = reopened
        .session()
        .document()
        .path()
        .unwrap()
        .strip_prefix(root)
        .unwrap();
    assert!(nara_editor_core::detect_autosave_recovery(root, path).is_none());
}

#[test]
fn shutdown_drops_pending_import_and_autosave_without_touching_the_new_project() {
    let (root, mut old) = fixture();
    let (_other, mut new) = fixture();
    let source = root.path().join("stale.2d.wesl");
    fs::write(&source, "// stale").unwrap();
    let (started, ready) = std::sync::mpsc::channel();
    for i in 0..2 {
        let tx = started.clone();
        old.scheduler.submitter().submit(
            JobLane::IoBounded,
            None,
            format!("hold {i}"),
            move |job| {
                tx.send(()).unwrap();
                while !job.cancelled() {
                    std::thread::yield_now();
                }
                Background::Process
            },
        );
    }
    ready.recv().unwrap();
    ready.recv().unwrap();
    old.queue_external_files("", &[source]);
    old.create(Vec2::ZERO, None, None).unwrap();
    let now = std::time::Instant::now();
    old.tick_autosave(now);
    old.tick_autosave(now + std::time::Duration::from_secs(30));
    old.shutdown();
    assert!(old.drain_background_jobs_for_test().is_empty());
    assert!(!root.path().join("assets/stale.2d.wesl").exists());
    assert!(!new.poll_jobs());
    assert!(!new.project.asset_directory().join("stale.2d.wesl").exists());
    assert!(!new.session().is_dirty());
    assert!(new.selected_asset.is_none());
}

#[test]
fn replacing_workspace_revokes_before_blocked_job_exits() {
    use std::{sync::mpsc, time::Duration};
    let (_first, old) = fixture();
    let (_second, mut next) = fixture();
    let tracker = old.retirements.clone();
    next.retirements = tracker.clone();
    let (started, ready) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let context =
        old.scheduler
            .submitter()
            .submit(JobLane::ExclusiveProcess, None, "slow", move |_| {
                started.send(()).unwrap();
                let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
                done.send(released).unwrap();
                Background::Process
            });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    next.replace_previous(old);
    assert!(context.cancelled());
    next.shutdown();
    assert!(!tracker.wait(Duration::ZERO));
    release.send(()).unwrap();
    assert!(tracker.wait(Duration::from_secs(5)));
    assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap());
}
