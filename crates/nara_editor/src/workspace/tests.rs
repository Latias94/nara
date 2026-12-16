use super::*;
use nara_editor_core::play::{
    LiveFieldAddress, LiveFieldSample, LiveSampleStamp, LiveSceneInstanceId, PlayBaselineSnapshot,
    PostPlayReview, SamplePhase,
};
use nara_editor_core::viewport::{Gizmo2D, GizmoDelta2D, GizmoSelection2D, WorldPoint};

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
        row.typed::<Transform2d>().unwrap().unwrap().translation,
        Vec2::ZERO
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
            .typed::<Transform2d>()
            .unwrap()
            .unwrap()
            .rotation
    };
    assert_eq!(rotation(&ws), 1.25);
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
        stamp: LiveSampleStamp {
            session_epoch: 9,
            control_gen: 1,
            fixed_tick: 3,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target: baseline.provenance(entity).unwrap().target,
            component: ComponentTypeId::new("nara.Transform2d"),
            path: "rotation".parse().unwrap(),
        },
        value: ComponentValue::f64(1.25).unwrap(),
    };
    ws.review_live(PostPlayReview::new(baseline, None, false, [sample]).unwrap());
    ws.post_play_review_open = true;
}

#[test]
fn native_workspace_polls_the_published_editor_control_endpoint() {
    use nara_project::workflow::mcp::{McpOptions, serve_io};
    let (_copy, mut ws) = fixture();
    let runtime = tempfile::tempdir().unwrap();
    ws.bind_control_at(runtime.path());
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
        String::from_utf8(output).unwrap()
    });
    while !client.is_finished() {
        ws.poll_control();
        std::thread::yield_now();
    }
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
    assert!(saved.failures.is_empty() && saved.cook_diagnostics.is_empty());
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
